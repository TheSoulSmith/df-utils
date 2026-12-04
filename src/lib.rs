/// Backend for the compiler. Handles multithreaded chunk submission, compilation, and stitching.
pub mod compiler_backend;
/// Low-end compilation. Mostly handles direct representation of DF code as Rust data,
/// as well as a little bit of higher-level stuff like operations sequencing.
pub mod low;
/// This module handles text interpretation.
/// It isn't specifically DF-related, but it is conveniant if you are making a text language.
pub mod text;
