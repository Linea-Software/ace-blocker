//! HTML-side resistance script injection and Content-Security-Policy rewriting.

pub mod csp;
pub mod injection;

pub use csp::{
    csp_headers_block_script_injection, generate_nonce, modify_csp_headers_with_nonce,
};
pub use injection::{
    PrefixInjectionOutcome, inject_scripts_prefix_with_nonce, inject_scripts_with_nonce,
};
