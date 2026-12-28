//! Shared crate-private validation for bare executable names and disallowed shell interpreters.

pub(crate) const DISALLOWED_SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "fish",
    "cmd",
    "cmd.exe",
    "powershell",
    "powershell.exe",
    "pwsh",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgramValidationError {
    Empty,
    ContainsPathSeparator,
    DisallowedShell,
}

/// Validates that `program` is a non-empty bare executable name and not a disallowed shell
/// interpreter, returning the trimmed program name on success.
pub(crate) fn validate_bare_non_shell_program(
    program: &str,
) -> Result<&str, ProgramValidationError> {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return Err(ProgramValidationError::Empty);
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Err(ProgramValidationError::ContainsPathSeparator);
    }
    if DISALLOWED_SHELLS.contains(&trimmed.to_ascii_lowercase().as_str()) {
        return Err(ProgramValidationError::DisallowedShell);
    }
    Ok(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_all_ten_disallowed_shells() {
        assert_eq!(DISALLOWED_SHELLS.len(), 10);
        for shell in [
            "sh",
            "bash",
            "zsh",
            "dash",
            "fish",
            "cmd",
            "cmd.exe",
            "powershell",
            "powershell.exe",
            "pwsh",
        ] {
            assert_eq!(
                validate_bare_non_shell_program(shell),
                Err(ProgramValidationError::DisallowedShell),
                "expected '{shell}' to be rejected as disallowed shell"
            );
        }
    }

    #[test]
    fn rejects_mixed_case_and_padded_disallowed_shells() {
        for shell in [
            "SH",
            "Bash",
            "ZSH",
            "DaSh",
            "  FISH  ",
            "CMD",
            "Cmd.Exe",
            "PowerShell",
            "PowerShell.EXE",
            "PwSh",
        ] {
            assert_eq!(
                validate_bare_non_shell_program(shell),
                Err(ProgramValidationError::DisallowedShell),
                "expected '{shell}' to be rejected as disallowed shell"
            );
        }
    }

    #[test]
    fn rejects_empty_and_whitespace_only_inputs() {
        for empty in ["", " ", "   ", "\t\n"] {
            assert_eq!(
                validate_bare_non_shell_program(empty),
                Err(ProgramValidationError::Empty),
                "expected {empty:?} to be rejected as empty"
            );
        }
    }

    #[test]
    fn rejects_forward_and_backslash_path_separators() {
        for path in [
            "/bin/sh",
            "/usr/local/bin/xavier",
            "./claude",
            "tools/codex",
            "C:\\Windows\\System32\\cmd.exe",
            "dir\\xavier",
            "\\",
            "/",
        ] {
            assert_eq!(
                validate_bare_non_shell_program(path),
                Err(ProgramValidationError::ContainsPathSeparator),
                "expected '{path}' to be rejected for containing a path separator"
            );
        }
    }

    #[test]
    fn accepts_valid_bare_executable_names() {
        for (input, expected) in [
            ("xavier", "xavier"),
            ("claude", "claude"),
            ("codex", "codex"),
            ("gemini", "gemini"),
            ("git", "git"),
            ("  my-tool_1.0  ", "my-tool_1.0"),
        ] {
            assert_eq!(validate_bare_non_shell_program(input), Ok(expected));
        }
    }
}
