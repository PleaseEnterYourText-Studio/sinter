// Final bootstrap step for `sinter-node-lite`: verifies that every specifier
// in the host's export table registered a module and seals the registry.
// Runs after path_bootstrap.js and events_bootstrap.js; a mismatch throws out
// of `NodeLiteExtension::bootstrap_js`, so runtime registration fails loudly.
(() => {
    'use strict';

    const internals = globalThis[Symbol.for('sinter.nodeLite.internal')];
    if (internals === undefined) {
        return;
    }
    internals.finish();
})();
