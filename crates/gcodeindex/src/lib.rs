//! Hub HTTP routes and hub jobs for the code index. Storage and graph operations live in
//! gcode.

mod family;
pub mod jobs;

pub use family::CodeIndexFamily;
