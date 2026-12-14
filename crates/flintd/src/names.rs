//! Docker-style friendly names (`brave-otter`) and short ids.

use rand::Rng as _;

const ADJECTIVES: &[&str] = &[
    "amber",
    "bold",
    "brave",
    "bright",
    "calm",
    "clever",
    "cosmic",
    "crimson",
    "curious",
    "daring",
    "eager",
    "fancy",
    "gentle",
    "golden",
    "happy",
    "hidden",
    "jolly",
    "keen",
    "lively",
    "lucid",
    "mellow",
    "nimble",
    "noble",
    "proud",
    "quiet",
    "rapid",
    "shiny",
    "silent",
    "smooth",
    "solar",
    "spry",
    "stellar",
    "swift",
    "tidy",
    "vivid",
    "witty",
    "zesty",
    "azure",
    "lunar",
    "mighty",
    "plucky",
    "rosy",
    "rugged",
    "sandy",
    "teal",
    "trusty",
    "velvet",
    "wandering",
    "wild",
    "young",
];

const NOUNS: &[&str] = &[
    "otter", "badger", "beetle", "bison", "cactus", "condor", "coral", "crane", "dolphin", "eagle",
    "falcon", "fern", "finch", "fox", "gecko", "heron", "ibex", "jaguar", "koala", "lemur",
    "llama", "lynx", "marlin", "moth", "narwhal", "ocelot", "orca", "osprey", "panda", "parrot",
    "pelican", "pika", "puffin", "quail", "raven", "salmon", "seal", "shark", "sparrow", "stork",
    "swan", "tapir", "tern", "tiger", "toucan", "walrus", "weasel", "whale", "wolf", "wren",
];

pub fn generate() -> String {
    let mut rng = rand::rng();
    let a = ADJECTIVES[rng.random_range(0..ADJECTIVES.len())];
    let n = NOUNS[rng.random_range(0..NOUNS.len())];
    // Names are uniqueness-checked by the caller; collisions here are cheap.
    format!("{a}-{n}")
}

/// 12-character hex id (docker-style short id).
pub fn new_id() -> String {
    let mut rng = rand::rng();
    let mut bytes = [0u8; 6];
    rng.fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Validate a user-supplied VM name: lowercase, digits, `_`, `.`, `-`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-'))
        && !name.starts_with('-')
}

#[cfg(test)]
mod tests {
    #[test]
    fn generated_names_are_valid() {
        for _ in 0..20 {
            let n = super::generate();
            assert!(super::valid_name(&n), "{n}");
            assert!(n.contains('-'));
        }
    }

    #[test]
    fn rejects_bad_names() {
        assert!(!super::valid_name("UPPER"));
        assert!(!super::valid_name("-lead"));
        assert!(!super::valid_name(""));
        assert!(super::valid_name("web-1.blue"));
    }
}
