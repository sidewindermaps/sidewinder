//! Environment variables prefixed with `SIDEWINDER_`.
use std::ffi::OsString;

pub fn var_os(name: &str) -> Option<OsString> {
    std::env::var_os(format!("SIDEWINDER_{name}"))
}

pub fn var(name: &str) -> Result<String, std::env::VarError> {
    var_os(name)
        .ok_or(std::env::VarError::NotPresent)?
        .into_string()
        .map_err(std::env::VarError::NotUnicode)
}
