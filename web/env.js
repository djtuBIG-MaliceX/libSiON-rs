// Host shim for the wasm `env` import module.
//
// On bare wasm32-unknown-unknown the std clocks trap, so src/random.rs and
// mml_parser::ticks_msec borrow miniquad's `env.now` import (monotonic
// milliseconds) for RNG seeding and parser tick timing. Macroquad's gl.js
// supplies that import for the sion-mq build; a plain wasm-bindgen page must
// provide it itself. The generated glue does
// `import * as import1 from "env"`, which index.html resolves here via an
// import map.
export function now() {
  return performance.now();
}