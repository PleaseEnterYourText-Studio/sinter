//! Single-file pipeline: parse → semantic → intercept → transform → codegen.
//!
//! The compile step never touches the file system and never resolves
//! specifiers; it returns the static dependency specifiers for the loader to
//! resolve. That split keeps every failure attributable to one file and makes
//! the cache tier purely key-driven.

use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, CallExpression, ExportAllDeclaration, ExportFromDeclaration, Expression,
    ImportDeclaration, ImportExpression, StringLiteral,
};
use oxc_ast_visit::Visit;
use oxc_codegen::{Codegen, CodegenOptions};
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::{SourceType, Span};
use oxc_transformer::{JsxOptions, JsxRuntime, TransformOptions, Transformer};

use crate::error::join_diagnostics;
use crate::options::TsOptions;

/// How a dependency edge was written in the source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpecifierKind {
    /// `import ... from 'x'` / `export ... from 'x'` / `import('x')`.
    Import,
    /// `require('x')` with a string literal (CJS edge, normalized).
    Require,
}

/// One static dependency edge discovered in the source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StaticSpecifier {
    pub(crate) text: String,
    pub(crate) kind: SpecifierKind,
}

/// Compiled output of one file.
pub(crate) struct CompiledSource {
    pub(crate) code: String,
    /// Source map JSON when [`TsOptions::source_maps`] is on.
    pub(crate) source_map: Option<String>,
    /// Dependency specifiers in source order.
    pub(crate) specifiers: Vec<StaticSpecifier>,
}

/// Stage that failed, mapping onto [`crate::LoaderError`] variants.
pub(crate) enum CompileFailure {
    /// Syntax/semantic diagnostics from the parser or semantic analysis.
    Parse(String),
    /// Diagnostics from the transformer.
    Transform(String),
    /// A `require(expr)` / `import(expr)` with a non-literal argument.
    DynamicSpecifier(Span),
    /// Extension not in the supported set.
    UnsupportedExtension(String),
}

/// Compiles one in-memory source into JavaScript, collecting dependency
/// specifiers.
///
/// Pure function of `(path, source, options)`: no I/O, no resolution. The
/// `path` only picks the [`SourceType`] and appears in source maps.
pub(crate) fn compile(
    path: &Path,
    source: &str,
    options: &TsOptions,
) -> Result<CompiledSource, CompileFailure> {
    let source_type = SourceType::from_path(path).map_err(|_| {
        CompileFailure::UnsupportedExtension(
            path.extension()
                .map(|ext| format!(".{}", ext.to_string_lossy()))
                .unwrap_or_else(|| "<none>".to_owned()),
        )
    })?;

    let allocator = Allocator::default();
    let parser_return = Parser::new(&allocator, source, source_type).parse();
    if parser_return.diagnostics.has_errors() {
        return Err(CompileFailure::Parse(join_diagnostics(
            parser_return.diagnostics,
        )));
    }

    // Collect static specifiers before the transform, which may drop
    // type-only imports entirely.
    let mut collector = SpecifierCollector::default();
    collector.visit_program(&parser_return.program);
    if let Some(failure) = collector.failure {
        return Err(failure);
    }

    // Semantic analysis with syntax checking; the scoping drives the
    // transformer and (updated) the code generator.
    //
    // `with_enum_eval(true)` is REQUIRED by oxc's TypeScript transform to
    // lower `enum` declarations (without it the transformer panics); the
    // fixture `fixtures/src/app.ts` contains an enum precisely so this
    // contract stays covered by tests.
    let semantic_return = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .with_enum_eval(true)
        .build(&parser_return.program);
    if semantic_return.diagnostics.has_errors() {
        return Err(CompileFailure::Parse(join_diagnostics(
            semantic_return.diagnostics,
        )));
    }
    let scoping = semantic_return.semantic.into_scoping();

    // Type erasure only: default options leave every env transform off
    // (LibJS is a modern engine). `.tsx` needs the JSX plugin explicitly;
    // the classic runtime keeps output free of `react/jsx-runtime` imports —
    // the embedding app supplies the element factory.
    let mut transform_options = TransformOptions::default();
    if source_type.is_jsx() {
        transform_options.jsx = JsxOptions {
            jsx_plugin: true,
            runtime: JsxRuntime::Classic,
            ..JsxOptions::default()
        };
    }
    let transformer = Transformer::new(&allocator, path, &transform_options);
    let mut program = parser_return.program;
    let transformer_return = transformer.build_with_scoping(scoping, &mut program);
    if transformer_return.diagnostics.has_errors() {
        return Err(CompileFailure::Transform(join_diagnostics(
            transformer_return.diagnostics,
        )));
    }

    let codegen_options = CodegenOptions {
        source_map_path: options.source_maps.then(|| path.to_path_buf()),
        ..CodegenOptions::default()
    };
    let codegen_return = Codegen::new()
        .with_scoping(Some(transformer_return.scoping))
        .with_options(codegen_options)
        .build(&program);

    Ok(CompiledSource {
        code: codegen_return.code,
        source_map: codegen_return.map.map(|map| map.to_json_string()),
        specifiers: collector.specifiers,
    })
}

/// Gathers every static dependency edge from the AST.
///
/// * `import ... from 'x'` and `import 'x'` (skipping `import type`)
/// * `export ... from 'x'` and `export * from 'x'` (skipping `export type`)
/// * `import('x')` — string literal only; anything else aborts the compile
/// * `require('x')` — string literal only (CJS edge normalization)
#[derive(Default)]
struct SpecifierCollector {
    specifiers: Vec<StaticSpecifier>,
    /// First hard failure (dynamic call site, unusable specifier), if any.
    failure: Option<CompileFailure>,
}

impl SpecifierCollector {
    /// Records the arguments of `require(...)` / `import(...)`.
    fn record_call(&mut self, span: Span, arguments: &[Argument<'_>], kind: SpecifierKind) {
        match arguments {
            [Argument::StringLiteral(literal)] => self.record_literal(literal, kind),
            _ => {
                // Missing argument or a non-literal expression: not
                // statically analyzable, therefore rejected.
                self.fail_unless_present(CompileFailure::DynamicSpecifier(span));
            }
        }
    }

    fn record_literal(&mut self, literal: &StringLiteral<'_>, kind: SpecifierKind) {
        match literal.value.as_str() {
            Some(text) => self.specifiers.push(StaticSpecifier {
                text: text.to_owned(),
                kind,
            }),
            None => self.fail_unless_present(CompileFailure::Parse(
                "module specifier contains a lone surrogate".to_owned(),
            )),
        }
    }

    fn fail_unless_present(&mut self, failure: CompileFailure) {
        if self.failure.is_none() {
            self.failure = Some(failure);
        }
    }
}

impl<'a> Visit<'a> for SpecifierCollector {
    fn visit_import_declaration(&mut self, declaration: &ImportDeclaration<'a>) {
        // `import type { X } from 'y'` never executes; do not create an edge.
        if declaration.import_kind.is_value() {
            self.record_literal(&declaration.source, SpecifierKind::Import);
        }
    }

    fn visit_export_from_declaration(&mut self, declaration: &ExportFromDeclaration<'a>) {
        if declaration.export_kind.is_value() {
            self.record_literal(&declaration.source, SpecifierKind::Import);
        }
    }

    fn visit_export_all_declaration(&mut self, declaration: &ExportAllDeclaration<'a>) {
        self.record_literal(&declaration.source, SpecifierKind::Import);
    }

    fn visit_import_expression(&mut self, expression: &ImportExpression<'a>) {
        match &expression.source {
            Expression::StringLiteral(literal) => {
                self.record_literal(literal, SpecifierKind::Import);
            }
            _ => self.fail_unless_present(CompileFailure::DynamicSpecifier(expression.span)),
        }
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let is_require = match &call.callee {
            Expression::Identifier(identifier) => identifier.name == "require",
            _ => false,
        };
        if is_require {
            self.record_call(call.span, &call.arguments, SpecifierKind::Require);
        }
    }
}
