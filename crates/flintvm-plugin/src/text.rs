//! Character-level rules for untrusted manifest text: identifiers that cannot
//! be confused with one another, values safe to hand to launchd, and escaping
//! for anything shown on a terminal.

/// Plugin names, artifact/service/credential IDs and setting keys:
/// `[a-z][a-z0-9-]{0,31}`. ASCII only, so no two distinct IDs can render alike
/// (no homoglyphs, no Unicode normalization collisions).
pub fn is_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Setting keys (`[config.KEY]`, `${config.KEY}`, `--set KEY=…`):
/// `[a-z][a-z0-9_]{0,31}`.
pub fn is_setting_key(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
}

pub const ID_RULE: &str = "use 1-32 characters: a lowercase ASCII letter, then a-z, 0-9 or '-'";

/// Characters that change how surrounding text is displayed without being
/// visible themselves: bidirectional overrides and isolates, zero-width
/// characters, the BOM and soft hyphen. They are how "trojan source" text
/// makes one value look like another.
pub fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
        | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
        | '\u{FFA0}' | '\u{FFF9}'..='\u{FFFB}' | '\u{E0000}'..='\u{E007F}')
}

/// Why a value that flows into argv, env or a generated file is unsafe, if it is.
/// Control characters cannot be represented in an XML 1.0 plist and NUL would
/// silently truncate a C string; invisible characters hide what will run.
pub fn unsafe_char(s: &str) -> Option<String> {
    s.chars().find_map(|c| {
        if c.is_control() {
            Some(format!("contains control character U+{:04X}", c as u32))
        } else if is_invisible(c) {
            Some(format!("contains invisible character U+{:04X}", c as u32))
        } else {
            None
        }
    })
}

/// Escape untrusted text for a terminal: control, invisible and bidi
/// characters become `\u{…}` (or `\n`, `\t`, `\r`), so publisher text can't
/// move the cursor, recolour the screen or reorder what you read.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() || is_invisible(c) => {
                out.push_str(&format!("\\u{{{:04x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Environment variable names a plugin service may set. Uppercase ASCII only.
pub fn is_env_key(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_uppercase() || b[0] == b'_')
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

/// Why an environment key is reserved, if it is. The launcher builds a clean
/// environment; these keys would let a manifest change how the loader, shell
/// or flintvm itself behaves, or point a service at someone else's socket.
pub fn reserved_env_key(key: &str) -> Option<&'static str> {
    const EXACT: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "IFS",
        "ENV",
        "BASH_ENV",
        "CDPATH",
        "SSH_AUTH_SOCK",
        "SSH_AGENT_PID",
        "DOCKER_HOST",
        "XPC_SERVICE_NAME",
        "__CF_USER_TEXT_ENCODING",
        "PYTHONPATH",
        "PYTHONSTARTUP",
        "PERL5LIB",
        "PERL5OPT",
        "RUBYOPT",
        "RUBYLIB",
        "NODE_OPTIONS",
        "NODE_PATH",
        "JAVA_TOOL_OPTIONS",
        "MallocStackLogging",
    ];
    const PREFIXES: &[(&str, &str)] = &[
        ("DYLD_", "dynamic loader control"),
        ("LD_", "dynamic loader control"),
        ("FLINTVM_", "flintvm's own configuration"),
        ("FLINT_", "flintvm's own configuration"),
        ("LAUNCH_", "launchd's own configuration"),
        ("MALLOC", "allocator debugging hooks"),
    ];
    if EXACT.contains(&key) {
        return Some("set by the launcher's clean environment, or changes how programs load");
    }
    PREFIXES
        .iter()
        .find(|(p, _)| key.starts_with(p))
        .map(|(_, why)| *why)
        .or_else(|| {
            (key.ends_with("_SOCKET") || key.ends_with("_SOCK"))
                .then_some("socket overrides are not allowed; pass sockets as ${run}/… arguments")
        })
}

/// Lowercase LDH hostname (letters, digits, hyphens; dot-separated labels) or
/// an IPv4 literal. IDNs must be given in punycode (`xn--…`) so the plan
/// shows exactly the name that will be resolved.
pub fn is_hostname(s: &str) -> bool {
    if s.is_empty() || s.len() > 253 || s.ends_with('.') {
        return false;
    }
    s.split('.').all(|label| {
        let b = label.as_bytes();
        !b.is_empty()
            && b.len() <= 63
            && b[0] != b'-'
            && b[b.len() - 1] != b'-'
            && b.iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
    })
}

/// Reduce a hostname such as `Ada's MacBook Pro.local` to a slug:
/// `adas-macbook-pro`.
pub fn slugify(s: &str, max_len: usize) -> String {
    let s = s.strip_suffix(".local").unwrap_or(s);
    let mut out = String::new();
    let mut dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if c == '\'' || c == '\u{2019}' {
            // "Ada's" → "adas", not "ada-s".
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    out.truncate(max_len.max(1));
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// `[a-z0-9][a-z0-9-]*`, the shape of a slug setting.
pub fn is_slug(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b[b.len() - 1] != b'-'
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_ascii_and_bounded() {
        assert!(is_id("hatchway"));
        assert!(is_id("vmd-flint"));
        assert!(is_id("a"));
        assert!(!is_id(""));
        assert!(!is_id("1abc"));
        assert!(!is_id("Hatchway"));
        assert!(!is_id("hatch_way"));
        assert!(!is_id(&"a".repeat(33)));
        // Cyrillic 'а' (U+0430) looks like Latin 'a'.
        assert!(!is_id("h\u{0430}tchway"));
        // Fullwidth and compatibility forms normalize to ASCII under NFKC.
        assert!(!is_id("ｈatchway"));
    }

    #[test]
    fn escape_neutralizes_terminal_control() {
        assert_eq!(escape("ok\x1b[31mred"), "ok\\u{001b}[31mred");
        assert_eq!(escape("a\u{202e}evil"), "a\\u{202e}evil");
        assert_eq!(escape("line\nnext"), "line\\nnext");
        assert_eq!(escape("zero\u{200b}width"), "zero\\u{200b}width");
        assert_eq!(escape("café"), "café");
        assert_eq!(escape("\u{9b}31m"), "\\u{009b}31m");
    }

    #[test]
    fn unsafe_chars_found() {
        assert!(unsafe_char("plain --flag=1 <&>]]>").is_none());
        assert!(unsafe_char("nul\0").is_some());
        assert!(unsafe_char("bell\x07").is_some());
        assert!(unsafe_char("rtl\u{202e}").is_some());
        assert!(unsafe_char("tag\u{e0041}").is_some());
    }

    #[test]
    fn env_keys() {
        assert!(is_env_key("RUST_LOG"));
        assert!(!is_env_key("rust_log"));
        assert!(!is_env_key("A-B"));
        assert!(reserved_env_key("DYLD_INSERT_LIBRARIES").is_some());
        assert!(reserved_env_key("LD_PRELOAD").is_some());
        assert!(reserved_env_key("PATH").is_some());
        assert!(reserved_env_key("FLINTVM_SOCKET").is_some());
        assert!(reserved_env_key("DOCKER_HOST").is_some());
        assert!(reserved_env_key("VMD_SOCKET").is_some());
        assert!(reserved_env_key("RUST_LOG").is_none());
    }

    #[test]
    fn hostnames_and_slugs() {
        assert!(is_hostname("hatchway.run"));
        assert!(is_hostname("xn--bcher-kva.example"));
        assert!(is_hostname("127.0.0.1"));
        assert!(!is_hostname("Hatchway.run"));
        assert!(!is_hostname("hatchway.run."));
        assert!(!is_hostname("bücher.example"));
        assert!(!is_hostname("-a.example"));
        assert!(!is_hostname("a..b"));
        assert_eq!(slugify("Ada's MacBook Pro.local", 32), "adas-macbook-pro");
        assert_eq!(slugify("studio", 32), "studio");
        assert_eq!(slugify("  --x--  ", 32), "x");
        assert_eq!(slugify("abcdefgh", 4), "abcd");
        assert_eq!(slugify("ab-cd", 3), "ab");
        assert!(is_slug("ada-studio"));
        assert!(!is_slug("ada-"));
        assert!(!is_slug("Ada"));
    }
}
