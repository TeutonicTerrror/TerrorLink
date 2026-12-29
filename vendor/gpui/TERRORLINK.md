GPUI 0.2.2 from crates.io, licensed under Apache-2.0. This copy omits examples, tests, and their Cargo targets.

TerrorLink adds a Linux-only Window::dispatch_overlay_event wrapper in src/window.rs because Window::dispatch_event exposes a private return type. The wrapper can be removed once GPUI makes dispatch callable downstream. Two float literals in src/taffy.rs explicitly specify f32 for Rust 1.100.
