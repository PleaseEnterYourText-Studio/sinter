// Fixture 1: shared types module — interfaces, unions, index access.
// Type-checked by `tsc --noEmit` (see tsconfig.json) and compiled by the
// sinter-ts pipeline test (`tests/fixtures.rs`); keep both green.

export interface Vec2 {
    readonly x: number;
    readonly y: number;
}

/** Restricting axis choice to a literal union, not any string. */
export type Axis = "x" | "y";

export function dot(a: Vec2, b: Vec2): number {
    return a.x * b.x + a.y * b.y;
}

export function pick(v: Vec2, axis: Axis): number {
    return v[axis];
}

export const ORIGIN: Vec2 = { x: 0, y: 0 };
