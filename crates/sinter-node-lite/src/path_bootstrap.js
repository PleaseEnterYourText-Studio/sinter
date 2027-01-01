// `node:path` (POSIX subset) for sinter-node-lite.
//
// Implements the POSIX half of Node 22's `node:path` with Node-compatible
// semantics and argument validation (the algorithms follow Node's documented
// POSIX behaviour; `tests/node_lite.rs` pins them against Node 22 outputs).
//
// Scope of this slice (documented boundaries in lib.rs):
//   * `path.posix` and the module's default export are the same object
//     (`path.posix === path`, as in Node on POSIX);
//   * no `win32` implementation, no `matchesGlob` and no legacy `_makeLong`;
//   * `resolve()`/`relative()` anchor relative inputs at the runtime's virtual
//     working directory `'/'` because `process.cwd()` does not exist yet.
(() => {
    'use strict';

    const internals = globalThis[Symbol.for('sinter.nodeLite.internal')];
    if (internals === undefined) {
        return;
    }
    const { checkString, invalidArgType } = internals;

    const CHAR_DOT = 46;
    const CHAR_FORWARD_SLASH = 47;

    // The runtime has no process.cwd() yet: absolute anchor for relative
    // inputs. Always a POSIX root, so `resolve()` is total.
    const VIRTUAL_CWD = '/';

    // Resolves `.` and `..` segments and collapses repeated separators.
    // Returns a string without leading or trailing separator; callers
    // re-attach the root and trailing separator from the original input.
    function normalizeString(path, allowAboveRoot) {
        const stack = [];
        for (const segment of path.split('/')) {
            if (segment.length === 0 || segment === '.') {
                continue;
            }
            if (segment === '..') {
                const last = stack.length > 0 ? stack[stack.length - 1] : undefined;
                if (last !== undefined && last !== '..') {
                    stack.pop();
                } else if (allowAboveRoot) {
                    stack.push('..');
                }
                continue;
            }
            stack.push(segment);
        }
        return stack.join('/');
    }

    function resolve(...args) {
        if (args.length === 0) {
            return VIRTUAL_CWD;
        }
        let resolvedPath = '';
        let resolvedAbsolute = false;
        for (let index = args.length - 1; index >= 0 && !resolvedAbsolute; index -= 1) {
            const part = args[index];
            checkString(part, `paths[${index}]`);
            if (part.length === 0) {
                continue;
            }
            resolvedPath = `${part}/${resolvedPath}`;
            resolvedAbsolute = part.charCodeAt(0) === CHAR_FORWARD_SLASH;
        }
        if (!resolvedAbsolute) {
            resolvedPath = `${VIRTUAL_CWD}/${resolvedPath}`;
            resolvedAbsolute = true;
        }
        resolvedPath = normalizeString(resolvedPath, !resolvedAbsolute);
        if (resolvedAbsolute) {
            return `/${resolvedPath}`;
        }
        return resolvedPath.length > 0 ? resolvedPath : '.';
    }

    function normalize(path) {
        checkString(path, 'path');
        if (path.length === 0) {
            return '.';
        }
        const isAbsolute = path.charCodeAt(0) === CHAR_FORWARD_SLASH;
        const trailingSeparator = path.charCodeAt(path.length - 1) === CHAR_FORWARD_SLASH;
        const body = normalizeString(path, !isAbsolute);
        if (body.length === 0) {
            if (isAbsolute) {
                return '/';
            }
            return trailingSeparator ? './' : '.';
        }
        const withRoot = isAbsolute ? `/${body}` : body;
        return trailingSeparator ? `${withRoot}/` : withRoot;
    }

    function isAbsolute(path) {
        checkString(path, 'path');
        return path.length > 0 && path.charCodeAt(0) === CHAR_FORWARD_SLASH;
    }

    function join(...args) {
        if (args.length === 0) {
            return '.';
        }
        const parts = [];
        for (let index = 0; index < args.length; index += 1) {
            const arg = args[index];
            checkString(arg, 'path');
            if (arg.length > 0) {
                parts.push(arg);
            }
        }
        if (parts.length === 0) {
            return '.';
        }
        return normalize(parts.join('/'));
    }

    function relative(from, to) {
        checkString(from, 'from');
        checkString(to, 'to');
        if (from === to) {
            return '';
        }
        const resolvedFrom = resolve(from);
        const resolvedTo = resolve(to);
        if (resolvedFrom === resolvedTo) {
            return '';
        }

        // Both resolved paths are absolute; compare everything after the root.
        const fromStart = 1;
        const fromLen = resolvedFrom.length - fromStart;
        const toStart = 1;
        const toLen = resolvedTo.length - toStart;
        const length = fromLen < toLen ? fromLen : toLen;
        let lastCommonSep = -1;
        let index = 0;
        for (; index < length; index += 1) {
            const fromCode = resolvedFrom.charCodeAt(fromStart + index);
            if (fromCode !== resolvedTo.charCodeAt(toStart + index)) {
                break;
            }
            if (fromCode === CHAR_FORWARD_SLASH) {
                lastCommonSep = index;
            }
        }
        if (index === length) {
            if (toLen > length) {
                if (resolvedTo.charCodeAt(toStart + index) === CHAR_FORWARD_SLASH) {
                    // `from` is the exact base directory of `to`.
                    return resolvedTo.slice(toStart + index + 1);
                }
                if (index === 0) {
                    // `from` is the root.
                    return resolvedTo.slice(toStart + index);
                }
            } else if (fromLen > length) {
                if (resolvedFrom.charCodeAt(fromStart + index) === CHAR_FORWARD_SLASH) {
                    // `to` is the exact base directory of `from`.
                    lastCommonSep = index;
                } else if (index === 0) {
                    // `to` is the root.
                    lastCommonSep = 0;
                }
            }
        }

        let out = '';
        for (let i = fromStart + lastCommonSep + 1; i <= resolvedFrom.length; i += 1) {
            if (i === resolvedFrom.length || resolvedFrom.charCodeAt(i) === CHAR_FORWARD_SLASH) {
                out += out.length === 0 ? '..' : '/..';
            }
        }
        return `${out}${resolvedTo.slice(toStart + lastCommonSep)}`;
    }

    function toNamespacedPath(path) {
        // Non-operation on POSIX; non-string values pass through unchanged,
        // matching Node.
        return path;
    }

    function dirname(path) {
        checkString(path, 'path');
        if (path.length === 0) {
            return '.';
        }
        const hasRoot = path.charCodeAt(0) === CHAR_FORWARD_SLASH;
        let end = -1;
        let matchedSlash = true;
        for (let index = path.length - 1; index >= 1; index -= 1) {
            if (path.charCodeAt(index) === CHAR_FORWARD_SLASH) {
                if (!matchedSlash) {
                    end = index;
                    break;
                }
            } else {
                matchedSlash = false;
            }
        }
        if (end === -1) {
            return hasRoot ? '/' : '.';
        }
        if (hasRoot && end === 1) {
            return '//';
        }
        return path.slice(0, end);
    }

    function basename(path, suffix) {
        if (suffix !== undefined) {
            checkString(suffix, 'suffix');
        }
        checkString(path, 'path');
        let start = 0;
        let end = -1;
        let matchedSlash = true;

        if (suffix !== undefined && suffix.length > 0 && suffix.length <= path.length) {
            if (suffix === path) {
                return '';
            }
            let extIndex = suffix.length - 1;
            let firstNonSlashEnd = -1;
            for (let index = path.length - 1; index >= 0; index -= 1) {
                const code = path.charCodeAt(index);
                if (code === CHAR_FORWARD_SLASH) {
                    if (!matchedSlash) {
                        start = index + 1;
                        break;
                    }
                } else {
                    if (firstNonSlashEnd === -1) {
                        matchedSlash = false;
                        firstNonSlashEnd = index + 1;
                    }
                    if (extIndex >= 0) {
                        if (code === suffix.charCodeAt(extIndex)) {
                            extIndex -= 1;
                            if (extIndex === -1) {
                                end = index;
                            }
                        } else {
                            extIndex = -1;
                            end = firstNonSlashEnd;
                        }
                    }
                }
            }
            if (start === end) {
                end = firstNonSlashEnd;
            } else if (end === -1) {
                end = path.length;
            }
            return path.slice(start, end);
        }

        for (let index = path.length - 1; index >= 0; index -= 1) {
            if (path.charCodeAt(index) === CHAR_FORWARD_SLASH) {
                if (!matchedSlash) {
                    start = index + 1;
                    break;
                }
            } else if (end === -1) {
                matchedSlash = false;
                end = index + 1;
            }
        }
        if (end === -1) {
            return '';
        }
        return path.slice(start, end);
    }

    function extname(path) {
        checkString(path, 'path');
        let startDot = -1;
        let startPart = 0;
        let end = -1;
        let matchedSlash = true;
        let preDotState = 0;
        for (let index = path.length - 1; index >= 0; index -= 1) {
            const code = path.charCodeAt(index);
            if (code === CHAR_FORWARD_SLASH) {
                if (!matchedSlash) {
                    startPart = index + 1;
                    break;
                }
                continue;
            }
            if (end === -1) {
                matchedSlash = false;
                end = index + 1;
            }
            if (code === CHAR_DOT) {
                if (startDot === -1) {
                    startDot = index;
                } else if (preDotState !== 1) {
                    preDotState = 1;
                }
            } else if (startDot !== -1) {
                preDotState = -1;
            }
        }
        if (
            startDot === -1 ||
            end === -1 ||
            preDotState === 0 ||
            (preDotState === 1 && startDot === end - 1 && startDot === startPart + 1)
        ) {
            return '';
        }
        return path.slice(startDot, end);
    }

    function formatExt(ext) {
        if (!ext) {
            return '';
        }
        return ext[0] === '.' ? ext : `.${ext}`;
    }

    function format(pathObject) {
        if (pathObject === null || Array.isArray(pathObject) || typeof pathObject !== 'object') {
            throw invalidArgType('pathObject', 'object', pathObject);
        }
        const dir = pathObject.dir || pathObject.root;
        const base = pathObject.base || `${pathObject.name || ''}${formatExt(pathObject.ext)}`;
        if (!dir) {
            return base;
        }
        return dir === pathObject.root ? `${dir}${base}` : `${dir}/${base}`;
    }

    function parse(path) {
        checkString(path, 'path');
        const result = { root: '', dir: '', base: '', ext: '', name: '' };
        if (path.length === 0) {
            return result;
        }
        const isAbsolute = path.charCodeAt(0) === CHAR_FORWARD_SLASH;
        let start = 0;
        if (isAbsolute) {
            result.root = '/';
            start = 1;
        }
        let startDot = -1;
        let startPart = 0;
        let end = -1;
        let matchedSlash = true;
        let preDotState = 0;
        let index = path.length - 1;
        for (; index >= start; index -= 1) {
            const code = path.charCodeAt(index);
            if (code === CHAR_FORWARD_SLASH) {
                if (!matchedSlash) {
                    startPart = index + 1;
                    break;
                }
                continue;
            }
            if (end === -1) {
                matchedSlash = false;
                end = index + 1;
            }
            if (code === CHAR_DOT) {
                if (startDot === -1) {
                    startDot = index;
                } else if (preDotState !== 1) {
                    preDotState = 1;
                }
            } else if (startDot !== -1) {
                preDotState = -1;
            }
        }
        if (end !== -1) {
            const baseStart = startPart === 0 && isAbsolute ? 1 : startPart;
            if (
                startDot === -1 ||
                preDotState === 0 ||
                (preDotState === 1 && startDot === end - 1 && startDot === startPart + 1)
            ) {
                result.base = path.slice(baseStart, end);
                result.name = result.base;
            } else {
                result.name = path.slice(baseStart, startDot);
                result.base = path.slice(baseStart, end);
                result.ext = path.slice(startDot, end);
            }
        }
        if (startPart > 0) {
            result.dir = path.slice(0, startPart - 1);
        } else if (isAbsolute) {
            result.dir = '/';
        }
        return result;
    }

    const pathModule = {
        resolve,
        normalize,
        isAbsolute,
        join,
        relative,
        toNamespacedPath,
        dirname,
        basename,
        extname,
        format,
        parse,
        sep: '/',
        delimiter: ':',
        posix: null,
    };
    // On POSIX systems Node's `path.posix === path`; mirror that so code
    // doing `path.posix.join(...)` on the default import works unchanged.
    pathModule.posix = pathModule;

    const namespace = internals.createNamespace({
        default: pathModule,
        resolve,
        normalize,
        isAbsolute,
        join,
        relative,
        toNamespacedPath,
        dirname,
        basename,
        extname,
        format,
        parse,
        sep: '/',
        delimiter: ':',
        posix: pathModule,
    });
    internals.register('node:path', namespace);
})();
