//! `coil doc`: documentation from `///` comments. Sources are parsed into a
//! documentation model ([`model::DocSet`]), which themes (minijinja
//! templates) turn into HTML, Markdown or man pages; `coil doc show` renders
//! one page in the terminal.
pub mod app;
pub mod assemble;
pub mod check;
pub mod config;
pub mod docs;
pub mod extract;
pub mod find;
pub mod library;
pub mod markup;
pub mod model;
pub mod render;
pub mod theme;
