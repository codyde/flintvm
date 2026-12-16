//! `${…}` references. The whole language: `${run}`, `${state}`,
//! `${config_dir}`, `${config.KEY}` and (in file data only) `${auth.OUTPUT}`.
//! No recursion, no environment lookups, no shell, no defaults syntax.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ref {
    Run,
    State,
    ConfigDir,
    Config(String),
    Auth(String),
    /// The installed path of an artifact.
    Artifact(String),
}

impl std::fmt::Display for Ref {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Ref::Run => f.write_str("${run}"),
            Ref::State => f.write_str("${state}"),
            Ref::ConfigDir => f.write_str("${config_dir}"),
            Ref::Config(k) => write!(f, "${{config.{k}}}"),
            Ref::Auth(k) => write!(f, "${{auth.{k}}}"),
            Ref::Artifact(k) => write!(f, "${{artifact.{k}}}"),
        }
    }
}

/// Where a template appears; decides which references are allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    Arg,
    Env,
    FileData,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Lit(String),
    Ref(Ref),
}

fn parse_ref(inner: &str) -> Result<Ref, String> {
    match inner {
        "run" => return Ok(Ref::Run),
        "state" => return Ok(Ref::State),
        "config_dir" => return Ok(Ref::ConfigDir),
        _ => {}
    }
    let (ns, key) = inner.split_once('.').ok_or_else(|| unknown(inner))?;
    match ns {
        "config" if crate::text::is_setting_key(key) => Ok(Ref::Config(key.into())),
        "auth" if crate::text::is_id(key) => Ok(Ref::Auth(key.into())),
        "artifact" if crate::text::is_id(key) => Ok(Ref::Artifact(key.into())),
        _ => Err(unknown(inner)),
    }
}

fn unknown(inner: &str) -> String {
    format!(
        "${{{}}} is not a known reference; use ${{run}}, ${{state}}, ${{config_dir}}, ${{config.KEY}}, ${{artifact.ID}} or ${{auth.OUTPUT}}",
        crate::text::escape(inner)
    )
}

/// Split a template into literal text and references.
pub fn parse(s: &str) -> Result<Vec<Piece>, String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        if start > 0 {
            out.push(Piece::Lit(rest[..start].to_string()));
        }
        let after = &rest[start + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| "has an unterminated ${".to_string())?;
        out.push(Piece::Ref(parse_ref(&after[..end])?));
        rest = &after[end + 1..];
    }
    if !rest.is_empty() {
        out.push(Piece::Lit(rest.to_string()));
    }
    Ok(out)
}

/// Every reference in a template.
pub fn refs(s: &str) -> Result<Vec<Ref>, String> {
    Ok(parse(s)?
        .into_iter()
        .filter_map(|p| match p {
            Piece::Ref(r) => Some(r),
            Piece::Lit(_) => None,
        })
        .collect())
}

/// A value that is exactly one reference, such as `"${config.max_boxes}"`;
/// these keep the referenced value's type.
pub fn whole_ref(s: &str) -> Option<Ref> {
    match parse(s).ok()?.as_slice() {
        [Piece::Ref(r)] => Some(r.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_templates() {
        assert_eq!(
            parse("--socket=${run}/c.sock").unwrap(),
            vec![
                Piece::Lit("--socket=".into()),
                Piece::Ref(Ref::Run),
                Piece::Lit("/c.sock".into())
            ]
        );
        assert_eq!(
            whole_ref("${config.max_boxes}"),
            Some(Ref::Config("max_boxes".into()))
        );
        assert_eq!(whole_ref("x${run}"), None);
        assert_eq!(
            parse("$HOME and $").unwrap(),
            vec![Piece::Lit("$HOME and $".into())]
        );
    }

    #[test]
    fn rejects_unknown_and_nested() {
        assert!(parse("${env.HOME}").is_err());
        assert!(parse("${HOME}").is_err());
        assert!(parse("${config.${config.x}}").is_err());
        assert!(parse("${run").is_err());
        assert!(parse("${config.Bad}").is_err());
        assert!(parse("$(whoami)").is_ok(), "no shell: literal text");
    }
}
