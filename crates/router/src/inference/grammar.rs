//! GBNF grammars for constrained decoding.
//!
//! The implementation lives in `bicycle-llm` together with the tool envelope
//! it constrains; this module keeps the historical
//! `crate::inference::grammar` path working for the router's provider API.

pub use bicycle_llm::agent::grammar::*;
