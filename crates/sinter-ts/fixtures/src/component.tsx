// Fixture 3: .tsx — classic-runtime JSX with self-contained typings.
//
// No @types/react dependency: the factory and JSX namespace are declared
// locally so `tsc --noEmit` type-checks the component with zero npm packages
// beyond typescript itself. The factory name matches what sinter-ts lowers
// JSX to (classic `React.createElement`), keeping tsc and the pipeline on the
// same contract.

interface JsxElement {
    readonly tag: string;
}

declare namespace React {
    function createElement(
        type: string,
        props: Record<string, unknown> | null,
        ...children: unknown[]
    ): JsxElement;
}

// The classic JSX runtime resolves the JSX namespace globally, so the
// declarations are hoisted with `declare global` (this file is a module).
declare global {
    namespace JSX {
        interface Element extends JsxElement {}
        // Loose intrinsic map: any lowercase tag with any attributes. This
        // fixture checks the *factory* contract, not an element catalogue.
        interface IntrinsicElements {
            [element: string]: Record<string, unknown>;
        }
    }
}

export function Greeting(props: { readonly name: string }): JSX.Element {
    return (
        <div className="greeting">
            Hello, {props.name}!
        </div>
    );
}
