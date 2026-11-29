#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented
    )
)]

//! Core library crate for Ariel, a modular and secure Wayland login greeter for `greetd`.

pub mod config;
pub mod greetd;
pub mod strings;
pub mod system;
pub mod ui;
