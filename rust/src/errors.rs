use std::fmt;

pub const EXIT_FAILURE: i32 = 127;
/// Something failed before the command could start.
pub const EXIT_NOT_STARTED: i32 = 120;
pub const KARMA_FAILED: i32 = 130;
pub const NEEDS_TEST_INIT: i32 = 133;
pub const DEVICES_GONE: i32 = 134;

#[derive(Debug)]
pub struct CliError {
    pub message: String,
    pub suggest_help: bool,
    pub code: i32,
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

pub fn fail(message: impl Into<String>) -> anyhow::Error {
    CliError {
        message: message.into(),
        suggest_help: false,
        code: EXIT_FAILURE,
    }
    .into()
}

pub fn fail_with_help(message: impl Into<String>) -> anyhow::Error {
    CliError {
        message: message.into(),
        suggest_help: true,
        code: EXIT_FAILURE,
    }
    .into()
}

pub fn fail_with_code(message: impl Into<String>, code: i32) -> anyhow::Error {
    CliError {
        message: message.into(),
        suggest_help: false,
        code,
    }
    .into()
}
