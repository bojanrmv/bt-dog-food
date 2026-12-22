//! Per-function cyclomatic complexity from source code.
//!
//! Source is parsed with tree-sitter; each language only describes which
//! syntax nodes are functions and which are decision points, and a shared
//! walker does the counting. See `docs/architecture.md`.
//!
//! ```
//! use dog_food_core::{analyze_source, Language};
//!
//! let functions = analyze_source("int Abs(int x) => x < 0 ? -x : x;", Language::CSharp)?;
//! assert_eq!(functions[0].name, "Abs");
//! assert_eq!(functions[0].complexity, 2);
//! # Ok::<(), dog_food_core::Error>(())
//! ```

pub mod coverage;
mod lang;
mod model;
pub mod mutate;
pub mod outline;
pub mod progress;
mod walker;

pub use lang::Language;
pub use model::{FileReport, FunctionMetrics};
pub use mutate::Mutant;

use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("unsupported file type: {0}")]
    Unsupported(String),
    #[error("could not read {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("could not load the {0:?} grammar")]
    Grammar(Language),
    #[error("parser gave up on {0}")]
    Parse(String),
    #[error("{0}")]
    Settings(String),
    /// A `dgf-disable` comment that cannot be used, with its 1-based line.
    #[error("line {line}: {message}")]
    Suppression { line: usize, message: String },
    /// dog-food itself failed on this source: a bug, kept to this one file.
    #[error(
        "{origin}: skipped, dog-food failed on it ({message}); please report this with the file"
    )]
    Internal { origin: String, message: String },
}

/// Runs `work` on one source, turning a panic into an error: the caller
/// skips that source and the others go on.
pub(crate) fn guarded<T>(
    origin: &str,
    work: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|payload| {
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic".to_string());
        Err(Error::Internal {
            origin: origin.to_string(),
            message,
        })
    })
}

/// Analyzes source text that is already in memory.
pub fn analyze_source(source: &str, language: Language) -> Result<Vec<FunctionMetrics>, Error> {
    let (functions, _) = guarded("<memory>", || analyze(source, language, "<memory>"))?;
    Ok(functions)
}

/// Reads and analyzes one file; the language is picked from its extension.
pub fn analyze_file(path: &Path) -> Result<FileReport, Error> {
    let display = path.display().to_string();
    let language = Language::from_path(path).ok_or_else(|| Error::Unsupported(display.clone()))?;
    let source = read_source(path).map_err(|source| Error::Io {
        path: display.clone(),
        source,
    })?;
    let (functions, has_errors) = guarded(&display, || analyze(&source, language, &display))?;
    Ok(FileReport {
        path: display,
        language,
        functions,
        has_errors,
    })
}

/// The text of a source file. UTF-16 is known by its byte order mark; what is
/// not UTF-8 otherwise is read as Latin-1, which older editors wrote: only
/// letters in comments and strings can differ from what was meant.
pub fn read_source(path: &Path) -> std::io::Result<String> {
    std::fs::read(path).map(decode)
}

/// The text in the bytes of a source file: see [`read_source`].
pub fn decode(bytes: Vec<u8>) -> String {
    let utf16 = |unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes[2..]
            .as_chunks()
            .0
            .iter()
            .map(|pair| unit(*pair))
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes.get(..2) {
        Some([0xff, 0xfe]) => utf16(u16::from_le_bytes),
        Some([0xfe, 0xff]) => utf16(u16::from_be_bytes),
        _ => String::from_utf8(bytes)
            .unwrap_or_else(|err| err.into_bytes().into_iter().map(char::from).collect()),
    }
}

fn analyze(
    source: &str,
    language: Language,
    origin: &str,
) -> Result<(Vec<FunctionMetrics>, bool), Error> {
    let (tree, text) = parse_prepared(source, language, origin)?;
    // Names come from the text the tree was parsed from: an `extension`
    // block is a class named `extension` there.
    let functions = walker::walk(&tree, text.as_bytes(), language.analyzer());
    Ok((functions, tree.root_node().has_error()))
}

/// FNV-1a, 64 bit, over parts kept apart: stable across Rust versions and
/// machines, unlike std's hasher, so it can key caches on disk.
pub fn fnv(parts: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.iter().chain(&[0xff]) {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

/// The syntax tree of `source`, and the text it was parsed from (`source`,
/// or a same-length form the grammar knows when it predates newer syntax),
/// for tools that work on the tree themselves.
pub fn parse_tree(source: &str, language: Language) -> Result<(tree_sitter::Tree, String), Error> {
    let (tree, text) = parse_prepared(source, language, "<memory>")?;
    Ok((tree, text.into_owned()))
}

/// Parses `source`. When it has syntax errors and the language knows newer
/// syntax its grammar does not (see `lang::prepare`), the source is parsed
/// again in those forms, which keep every byte in place, and the tree with
/// the fewest errors is used.
fn parse(source: &str, language: Language, origin: &str) -> Result<tree_sitter::Tree, Error> {
    Ok(parse_prepared(source, language, origin)?.0)
}

/// The tree, and the text it was parsed from (`source`, or its prepared
/// form): the same length, every node in the same place.
fn parse_prepared<'s>(
    source: &'s str,
    language: Language,
    origin: &str,
) -> Result<(tree_sitter::Tree, std::borrow::Cow<'s, str>), Error> {
    let tree = parse_text(source, language, origin)?;
    let mut best = (errors(&tree), tree, std::borrow::Cow::Borrowed(source));
    for prepared in language.analyzer().prepare(source) {
        if best.0 == 0 {
            break;
        }
        let retry = parse_text(&prepared, language, origin)?;
        let count = errors(&retry);
        if count < best.0 {
            best = (count, retry, prepared.into());
        }
    }
    Ok((best.1, best.2))
}

fn parse_text(source: &str, language: Language, origin: &str) -> Result<tree_sitter::Tree, Error> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&language.analyzer().grammar())
        .map_err(|_| Error::Grammar(language))?;
    parser
        .parse(source, None)
        .ok_or_else(|| Error::Parse(origin.to_string()))
}

/// How many error and missing nodes a tree has.
fn errors(tree: &tree_sitter::Tree) -> usize {
    error_nodes(tree.root_node())
}

fn error_nodes(node: tree_sitter::Node) -> usize {
    let own = usize::from(node.is_error() || node.is_missing());
    if !node.has_error() {
        return own;
    }
    let mut cursor = node.walk();
    own + node.children(&mut cursor).map(error_nodes).sum::<usize>()
}

#[cfg(test)]
mod guard_tests {
    use super::*;

    #[test]
    fn a_panic_on_one_source_is_an_error_for_it() {
        let failed = guarded::<()>("a.cs", || panic!("index out of bounds"));
        let text = failed.unwrap_err().to_string();
        assert!(text.starts_with("a.cs: skipped"), "{text}");
        assert!(text.contains("index out of bounds"), "{text}");
        let owned = guarded::<()>("b.cs", || panic!("{}", String::from("owned")));
        assert!(owned.unwrap_err().to_string().contains("owned"));
        assert_eq!(guarded("c.cs", || Ok(1)).unwrap(), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_are_read_in_the_encodings_editors_write() {
        let text = "// Gr\u{fc}n\nclass A { }";
        let utf16 = |mark: [u8; 2], unit: fn(u16) -> [u8; 2]| {
            let units = text.encode_utf16().flat_map(unit);
            decode(mark.into_iter().chain(units).collect())
        };
        assert_eq!(decode(text.into()), text);
        assert_eq!(utf16([0xff, 0xfe], u16::to_le_bytes), text);
        assert_eq!(utf16([0xfe, 0xff], u16::to_be_bytes), text);
        assert_eq!(decode(b"// Gr\xfcn\nclass A { }".to_vec()), text);
        assert_eq!(decode(Vec::new()), "");
    }
}
