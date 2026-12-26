### Changed

- **`unused-component-prop` checks internal exported React components.** The rule now checks a React component that a module exports when no entry point exposes it, regardless of export syntax (`export const`, `export { ... }`, `export function`, or `export default`). Components that a package or framework entry point exposes, or that carry a `@public` JSDoc tag, continue to abstain. (Fixes [#7194](https://github.com/fallow-rs/fallow/issues/7194))
