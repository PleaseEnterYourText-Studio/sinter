// Fixture 2: typical TS app surface — enums, generics, narrowing, satisfies.
// The point of the fixture: `tsc --noEmit` proves the *type* contract here is
// valid; the pipeline test proves type erasure preserves the *runtime*
// behaviour. If erasure silently drifted (e.g. dropped a value import along
// with `import type`), one of the two gates would catch it.

import { dot, ORIGIN, pick, Vec2, type Axis } from "./math";

export enum Mode {
    Fast = 1,
    Slow = 2,
}

interface Config {
    readonly name: string;
    readonly mode: Mode;
    readonly tags: readonly string[];
}

/** Generic with a constraint — erased, but the shape must survive. */
function firstTag<T extends { readonly tags: readonly string[] }>(config: T): string | undefined {
    return config.tags[0];
}

/** Exhaustiveness check that only compiles when the union is fully covered. */
function axisLabel(axis: Axis): string {
    switch (axis) {
        case "x":
            return "horizontal";
        case "y":
            return "vertical";
    }
}

export function describe(config: Config): string {
    const axis: Axis = config.mode === Mode.Fast ? "x" : "y";
    const origin: Vec2 = ORIGIN;
    const scaled = { x: origin.x * 2, y: origin.y * 2 } satisfies Vec2;
    const parts = [
        config.name,
        String(config.mode),
        firstTag(config) ?? "(no tags)",
        axisLabel(axis),
        String(dot(scaled, origin)),
        String(pick(scaled, axis)),
    ];
    return parts.join("|");
}
