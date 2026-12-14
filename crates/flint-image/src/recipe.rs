//! Flintfile: the tiny build recipe format for `flint build`.
//!
//! Supported instructions (one per line, `\` continues a line, `#` comments):
//!
//! ```text
//! FROM <oci reference or flint image>
//! DISK <size>                 (flint extension, e.g. 12G; default 8 GiB)
//! RUN <shell command>         (runs in the build VM via flint-agent)
//! COPY <host path> <guest path>
//! ENV <KEY>=<VALUE> ...
//! WORKDIR <path>
//! USER <name|uid[:group|gid]>
//! CMD ["arg", ...]            (or shell form: CMD command ...)
//! ENTRYPOINT ["arg", ...]     (or shell form)
//! ```

use crate::error::{Error, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipe {
    pub from: String,
    /// Optional `DISK` override in bytes. The daemon also accepts a request
    /// override; default is 8 GiB (10 GiB for the bundled agent Flintfile).
    pub disk_size: Option<u64>,
    pub steps: Vec<Step>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Run(String),
    Copy { src: String, dst: String },
    Env { key: String, value: String },
    Workdir(String),
    User(String),
    Cmd(Vec<String>),
    Entrypoint(Vec<String>),
}

/// Parse a Flintfile into a [`Recipe`].
pub fn parse_recipe(text: &str) -> Result<Recipe> {
    Recipe::parse(text)
}

impl Recipe {
    /// Parse a Flintfile.
    pub fn parse(text: &str) -> Result<Self> {
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0usize;
        let mut from: Option<String> = None;
        let mut disk_size: Option<u64> = None;
        let mut steps = Vec::new();

        while i < lines.len() {
            let start = i + 1;
            let mut logical = String::new();
            loop {
                if i >= lines.len() {
                    break;
                }
                let line = lines[i];
                i += 1;
                let trimmed_end = line.trim_end();
                // A trailing backslash continues the instruction (Dockerfile
                // style). Inside quotes this still joins, which is what people
                // expect from a recipe.
                if let Some(stripped) = trimmed_end.strip_suffix('\\') {
                    logical.push_str(stripped.trim_end());
                    logical.push(' ');
                    continue;
                }
                logical.push_str(line);
                break;
            }
            let line = logical.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (keyword, rest) = match line.split_once(char::is_whitespace) {
                Some((k, r)) => (k.to_ascii_uppercase(), r.trim()),
                None => (line.to_ascii_uppercase(), ""),
            };
            let err = |msg: &str| Error::Other(format!("Flintfile line {start}: {msg}"));

            if keyword == "FROM" {
                if from.is_some() {
                    return Err(err("duplicate FROM"));
                }
                if rest.is_empty() || rest.split_whitespace().count() != 1 {
                    return Err(err("FROM needs one image reference"));
                }
                from = Some(rest.to_string());
                continue;
            }
            if from.is_none() {
                return Err(err("the first instruction must be FROM"));
            }
            match keyword.as_str() {
                "DISK" => {
                    let bytes = parse_size(rest).map_err(|e| err(&e))?;
                    if bytes < 256 * 1024 * 1024 {
                        return Err(err("DISK must be at least 256M"));
                    }
                    disk_size = Some(bytes);
                }
                "RUN" => {
                    if rest.is_empty() {
                        return Err(err("RUN needs a command"));
                    }
                    steps.push(Step::Run(rest.to_string()));
                }
                "COPY" => {
                    let tokens = tokenize(rest).map_err(|e| err(&e))?;
                    if tokens.len() != 2 {
                        return Err(err("COPY needs exactly <host path> <guest path>"));
                    }
                    steps.push(Step::Copy {
                        src: tokens[0].clone(),
                        dst: tokens[1].clone(),
                    });
                }
                "ENV" => {
                    let tokens = tokenize(rest).map_err(|e| err(&e))?;
                    if tokens.is_empty() {
                        return Err(err("ENV needs KEY=VALUE"));
                    }
                    if tokens[0].contains('=') {
                        for token in tokens {
                            let Some((k, v)) = token.split_once('=') else {
                                return Err(err("ENV expects KEY=VALUE pairs"));
                            };
                            if k.is_empty() {
                                return Err(err("ENV key is empty"));
                            }
                            steps.push(Step::Env {
                                key: k.to_string(),
                                value: v.to_string(),
                            });
                        }
                    } else {
                        if tokens.len() < 2 {
                            return Err(err("ENV needs KEY=VALUE or KEY value"));
                        }
                        steps.push(Step::Env {
                            key: tokens[0].clone(),
                            value: tokens[1..].join(" "),
                        });
                    }
                }
                "WORKDIR" => {
                    if rest.is_empty() {
                        return Err(err("WORKDIR needs a path"));
                    }
                    steps.push(Step::Workdir(rest.to_string()));
                }
                "USER" => {
                    if rest.is_empty() || rest.split_whitespace().count() != 1 {
                        return Err(err("USER needs one name or uid"));
                    }
                    steps.push(Step::User(rest.to_string()));
                }
                "CMD" => steps.push(Step::Cmd(parse_command(rest).map_err(|e| err(&e))?)),
                "ENTRYPOINT" => {
                    steps.push(Step::Entrypoint(parse_command(rest).map_err(|e| err(&e))?))
                }
                other => return Err(err(&format!("unknown instruction {other}"))),
            }
        }

        let Some(from) = from else {
            return Err(Error::Other("Flintfile has no FROM instruction".into()));
        };
        Ok(Recipe {
            from,
            disk_size,
            steps,
        })
    }
}

fn parse_command(rest: &str) -> std::result::Result<Vec<String>, String> {
    if rest.is_empty() {
        return Err("CMD/ENTRYPOINT cannot be empty".into());
    }
    if rest.starts_with('[') {
        let argv: Vec<String> = serde_json::from_str(rest)
            .map_err(|e| format!("invalid JSON command array: {e}"))?;
        if argv.is_empty() {
            return Err("JSON command array is empty".into());
        }
        Ok(argv)
    } else {
        Ok(vec!["/bin/sh".into(), "-c".into(), rest.to_string()])
    }
}

fn parse_size(text: &str) -> std::result::Result<u64, String> {
    let s = text.trim();
    if s.is_empty() {
        return Err("empty size".into());
    }
    let split = s
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(s.len());
    let (number, suffix) = s.split_at(split);
    let n: u64 = number
        .parse()
        .map_err(|_| format!("invalid size {text:?}"))?;
    let mult: u64 = match suffix.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024u64.pow(4),
        other => return Err(format!("unknown size suffix {other:?}")),
    };
    n.checked_mul(mult).ok_or_else(|| "size overflow".into())
}

/// Split arguments on whitespace, honouring single/double quotes and
/// backslash escapes. Used by ENV and COPY.
fn tokenize(rest: &str) -> std::result::Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut started = false;
    for c in rest.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            started = true;
            continue;
        }
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        if in_double {
            match c {
                '"' => in_double = false,
                '\\' => escaped = true,
                _ => cur.push(c),
            }
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                started = true;
            }
            '"' => {
                in_double = true;
                started = true;
            }
            '\\' => {
                escaped = true;
                started = true;
            }
            c if c.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                cur.push(c);
                started = true;
            }
        }
    }
    if in_single || in_double || escaped {
        return Err("unterminated quote or escape".into());
    }
    if started {
        out.push(cur);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
# a comment
FROM ubuntu:24.04
DISK 12G
ENV DEBIAN_FRONTEND=noninteractive
ENV A=1 B="two words"
RUN apt-get update && \
    apt-get install -y curl \
    && rm -rf /var/lib/apt/lists/*
COPY "my file.txt" /work/
COPY src /opt/src
WORKDIR /work
USER agent
ENTRYPOINT ["/usr/local/bin/entry", "--flag"]
CMD echo hello
"#;

    #[test]
    fn parses_a_full_recipe() {
        let r = Recipe::parse(SAMPLE).unwrap();
        assert_eq!(r.from, "ubuntu:24.04");
        assert_eq!(r.disk_size, Some(12 * 1024 * 1024 * 1024));
        assert_eq!(
            r.steps,
            vec![
                Step::Env {
                    key: "DEBIAN_FRONTEND".into(),
                    value: "noninteractive".into()
                },
                Step::Env {
                    key: "A".into(),
                    value: "1".into()
                },
                Step::Env {
                    key: "B".into(),
                    value: "two words".into()
                },
                Step::Run(
                    "apt-get update &&     apt-get install -y curl     && rm -rf /var/lib/apt/lists/*".into()
                ),
                Step::Copy {
                    src: "my file.txt".into(),
                    dst: "/work/".into()
                },
                Step::Copy {
                    src: "src".into(),
                    dst: "/opt/src".into()
                },
                Step::Workdir("/work".into()),
                Step::User("agent".into()),
                Step::Entrypoint(vec!["/usr/local/bin/entry".into(), "--flag".into()]),
                Step::Cmd(vec!["/bin/sh".into(), "-c".into(), "echo hello".into()]),
            ]
        );
    }

    #[test]
    fn parses_json_cmd_and_legacy_env_forms() {
        let r = Recipe::parse(
            "FROM alpine\nENV FOO bar baz\nCMD [\"/bin/sh\", \"-c\", \"echo hi\"]\n",
        )
        .unwrap();
        assert_eq!(r.from, "alpine");
        assert_eq!(
            r.steps,
            vec![
                Step::Env {
                    key: "FOO".into(),
                    value: "bar baz".into()
                },
                Step::Cmd(vec!["/bin/sh".into(), "-c".into(), "echo hi".into()]),
            ]
        );
    }

    #[test]
    fn rejects_bad_recipes() {
        assert!(Recipe::parse("RUN echo hi\nFROM alpine\n").is_err());
        assert!(Recipe::parse("FROM alpine\nRUN\n").is_err());
        assert!(Recipe::parse("FROM alpine\nCOPY only-one\n").is_err());
        assert!(Recipe::parse("FROM alpine\nCMD [not json]\n").is_err());
        assert!(Recipe::parse("FROM alpine\nBOGUS x\n").is_err());
        assert!(Recipe::parse("RUN echo hi\n").is_err());
        assert!(Recipe::parse("FROM alpine\nFROM ubuntu\n").is_err());
        assert!(Recipe::parse("FROM alpine\nDISK 5M\n").is_err());
    }
}
