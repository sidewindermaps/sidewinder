//! Environment compatibility for existing installations. An empty new value wins.
use std::ffi::OsString;

pub fn var_os(name: &str) -> Option<OsString> {
    std::env::var_os(format!("SIDEWINDER_{name}")).or_else(|| std::env::var_os(format!("BYWAY_{name}")))
}

pub fn var(name: &str) -> Result<String, std::env::VarError> {
    var_os(name)
        .ok_or(std::env::VarError::NotPresent)?
        .into_string()
        .map_err(std::env::VarError::NotUnicode)
}
