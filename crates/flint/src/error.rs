//! CLI errors: one line saying what went wrong, one hint saying what to do.

use flint_client::Error as ClientError;

#[derive(Debug, Clone)]
pub struct CliError {
    pub message: String,
    pub hint: Option<String>,
    /// Stable machine-readable code (`error[code]:`), where one is defined.
    pub code: Option<String>,
    pub exit: i32,
    /// HTTP status from the daemon, when the error came from the API.
    #[allow(dead_code)]
    pub status: Option<u16>,
}

impl CliError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            hint: None,
            code: None,
            exit: 1,
            status: None,
        }
    }

    pub fn code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    #[allow(dead_code)]
    pub fn exit(mut self, code: i32) -> Self {
        self.exit = code;
        self
    }

    pub fn from_client(e: ClientError) -> Self {
        // The API already carries a human message and (usually) a hint; do not
        // decorate it with the HTTP status, which only the daemon cares about.
        if let ClientError::Status { status, body } = &e {
            return Self {
                message: body.error.clone(),
                hint: body.hint.clone(),
                code: None,
                exit: 1,
                status: Some(*status),
            };
        }
        let hint = e.hint().map(str::to_string).or_else(|| {
            e.status()
                .map(|_| "run `flintvm info` to check the daemon".to_string())
        });
        let mut err = CliError::new(e.to_string());
        err.hint = hint;
        err
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

impl From<String> for CliError {
    fn from(s: String) -> Self {
        CliError::new(s)
    }
}

impl From<&str> for CliError {
    fn from(s: &str) -> Self {
        CliError::new(s)
    }
}
