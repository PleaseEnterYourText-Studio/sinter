// Bootstrap for the `sinter-node-lite` extension: the builtin-module registry.
//
// `node:*` modules shipped by this crate register themselves into a private
// Map keyed by their bare `node:` specifier. The manifest of allowed
// specifiers is `sinter_ts::NODE_LITE_EXPORT_TABLE` (read through
// `op_node_builtin_specifiers`), the same constant `sinter-ts` gates imports
// with, so the compile-time allow list and the runtime surface cannot drift:
//
//   * a module may only register a specifier that is in the export table;
//   * every export-table entry must have a module registered before the
//     bootstrap finishes (registry_finalize.js) — otherwise runtime creation
//     fails loudly instead of producing a graph the runtime cannot serve.
//
// The host seam (and, in Week 5, the module executor's seam) is
// `globalThis.nodeLite.importModule(specifier)`: it returns the frozen
// ES-module-style namespace object an `import * as ns from '<specifier>'`
// will receive. Specifiers outside the export table throw
// `ERR_UNSUPPORTED_MODULE`, matching the design's whitelist-stop rule.
(() => {
    'use strict';

    const ops = Deno.core.ops;
    const specifiers = JSON.parse(ops.op_node_builtin_specifiers());
    const registry = new Map();
    let sealed = false;

    // Node-compatible argument validation helpers shared by the module
    // bootstraps. Messages mirror Node 22's `internal/validators` output for
    // the common cases (`ERR_INVALID_ARG_TYPE`, `ERR_OUT_OF_RANGE`); errors
    // are plain built-ins carrying a `code` property because the runtime has
    // no Node error classes yet.
    function describeReceived(value) {
        if (value === undefined) {
            return 'undefined';
        }
        if (value === null) {
            return 'null';
        }
        const type = typeof value;
        if (type === 'number' || type === 'boolean') {
            return `type ${type} (${String(value)})`;
        }
        if (type === 'bigint') {
            return `type bigint (${String(value)}n)`;
        }
        if (type === 'string') {
            return `type string ('${value}')`;
        }
        if (type === 'symbol') {
            return `type symbol (${String(value)})`;
        }
        if (type === 'function') {
            return `function ${value.name || ''}`;
        }
        let name = 'Object';
        try {
            const proto = Object.getPrototypeOf(value);
            if (proto === null) {
                return '[Object: null prototype] {}';
            }
            const ctor = value.constructor;
            if (
                typeof ctor === 'function' &&
                typeof ctor.name === 'string' &&
                ctor.name.length > 0
            ) {
                name = ctor.name;
            }
        } catch {
            // A throwing constructor getter keeps the generic name.
        }
        return `an instance of ${name}`;
    }

    function invalidArgType(name, expected, actual) {
        const error = new TypeError(
            `The "${name}" argument must be of type ${expected}. Received ${describeReceived(actual)}`,
        );
        error.code = 'ERR_INVALID_ARG_TYPE';
        return error;
    }

    // Node's "property must be an instance of X" variant, used for nested
    // option fields such as `options.signal`.
    function invalidPropertyInstance(name, expected, actual) {
        const error = new TypeError(
            `The "${name}" property must be an instance of ${expected}. Received ${describeReceived(actual)}`,
        );
        error.code = 'ERR_INVALID_ARG_TYPE';
        return error;
    }

    function outOfRange(name, actual, bound) {
        const error = new RangeError(
            `The value of "${name}" is out of range. It must be ${bound}. Received ${String(actual)}`,
        );
        error.code = 'ERR_OUT_OF_RANGE';
        return error;
    }

    function checkString(value, name) {
        if (typeof value !== 'string') {
            throw invalidArgType(name, 'string', value);
        }
    }

    // Node's `validateNumber(value, name, min, max)`: a non-number is a
    // TypeError, a NaN or out-of-range number is a RangeError.
    function checkNumber(value, name, min, max) {
        if (typeof value !== 'number') {
            throw invalidArgType(name, 'number', value);
        }
        const hasMin = min !== undefined;
        const hasMax = max !== undefined;
        if (
            (hasMin && value < min) ||
            (hasMax && value > max) ||
            ((hasMin || hasMax) && Number.isNaN(value))
        ) {
            const parts = [];
            if (hasMin) {
                parts.push(`>= ${min}`);
            }
            if (hasMax) {
                parts.push(`<= ${max}`);
            }
            throw outOfRange(name, value, parts.join(' and '));
        }
    }

    // Shared cross-bootstrap internals, keyed by a well-known symbol and
    // non-enumerable on globalThis (same pattern as `sinter.web.internal`).
    const INTERNAL_KEY = Symbol.for('sinter.nodeLite.internal');

    const internals = {
        invalidArgType,
        invalidPropertyInstance,
        outOfRange,
        checkString,
        checkNumber,
        describeReceived,

        // Registers the namespace object for `specifier`. Bootstrap-only: the
        // registry is sealed before any user code runs.
        register(specifier, namespace) {
            if (sealed) {
                throw new Error(
                    `sinter-node-lite: registry is sealed, cannot register '${specifier}'`,
                );
            }
            if (!specifiers.includes(specifier)) {
                throw new Error(
                    `sinter-node-lite: module '${specifier}' is not in NODE_LITE_EXPORT_TABLE`,
                );
            }
            if (registry.has(specifier)) {
                throw new Error(
                    `sinter-node-lite: duplicate registration for '${specifier}'`,
                );
            }
            registry.set(specifier, namespace);
        },

        // Builds the frozen ES-module-style namespace object for a builtin:
        // own keys sorted alphabetically, null prototype, `@@toStringTag`
        // `'Module'`, non-extensible — the shape `import * as ns` exposes.
        createNamespace(exports) {
            const namespace = Object.create(null);
            for (const key of Object.keys(exports).sort()) {
                Object.defineProperty(namespace, key, {
                    value: exports[key],
                    enumerable: true,
                    writable: false,
                    configurable: false,
                });
            }
            Object.defineProperty(namespace, Symbol.toStringTag, {
                value: 'Module',
                writable: false,
                enumerable: false,
                configurable: false,
            });
            return Object.freeze(namespace);
        },

        // Verifies that every allow-listed specifier has a module and seals
        // the registry. Called once by registry_finalize.js.
        finish() {
            for (const specifier of specifiers) {
                if (!registry.has(specifier)) {
                    throw new Error(
                        `sinter-node-lite: allow-listed builtin '${specifier}' has no runtime module`,
                    );
                }
            }
            sealed = true;
        },
    };

    Object.defineProperty(globalThis, INTERNAL_KEY, {
        value: internals,
        enumerable: false,
        writable: false,
        configurable: false,
    });

    function importModule(specifier) {
        if (typeof specifier !== 'string') {
            throw invalidArgType('specifier', 'string', specifier);
        }
        const namespace = registry.get(specifier);
        if (namespace === undefined) {
            const error = new Error(
                `Unsupported Node builtin module '${specifier}'. ` +
                    `sinter-node-lite ships: ${specifiers.join(', ')}`,
            );
            error.code = 'ERR_UNSUPPORTED_MODULE';
            throw error;
        }
        return namespace;
    }

    const api = Object.freeze({
        importModule,
        specifiers() {
            return specifiers.slice();
        },
    });
    Object.defineProperty(globalThis, 'nodeLite', {
        value: api,
        enumerable: false,
        writable: false,
        configurable: false,
    });
})();
