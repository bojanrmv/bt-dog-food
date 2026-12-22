//! Fingerprints of "these tests, as they are now, passed with this mutant":
//! what lets a survivor skip the tests that did not change since.
//!
//! A test's file alone does not say whether the test changed. So a file's
//! print also covers the test files it mentions (a base class, a shared
//! constant, an import), and those they mention. Every other file of the test
//! projects (helpers, fixtures, data) counts for all tests, and so does a test
//! file that such a helper mentions or that sets something up for the whole
//! project. When in doubt a file counts for more tests: that costs a run,
//! never a verdict.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

use regex::Regex;

use super::sandbox::Kind;
use super::{fnv, Reach};

/// A file of the chosen tests: its path relative to the root, with `/`.
pub struct TestSource {
    pub path: String,
    pub content: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct Prints {
    /// Each test file, with the test files it mentions.
    files: HashMap<String, u64>,
    /// What every test depends on.
    shared: u64,
}

/// A C# file with tests in it: `[Fact]`, `[SkippableTheory]`, `[TestCase(1)]`.
static HAS_TESTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[[^\]\n]*?\w*(Fact|Theory|Test|TestMethod|TestCase\w*)\b").expect("valid regex")
});

/// What acts on tests that do not name it.
static FOR_ALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\bglobal\s+using\b|\[\s*(assembly|module)\s*:|\bextension\s*(<[^>]*>)?\s*\(",
        r"|ModuleInitializer|CollectionDefinition|SetUpFixture",
        r"|Assembly(Initialize|Cleanup|Fixture)"
    ))
    .expect("valid regex")
});

/// The types a C# file declares, and its extension methods.
static DECLARED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:class|struct|record|interface|enum)\s+(\w+)",
        r"|\bdelegate\s[^;(]*?(\w+)\s*(?:<[^>]*>)?\s*\(",
        r"|(\w+)\s*(?:<[^>(]*>)?\s*\(\s*this\s"
    ))
    .expect("valid regex")
});

static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\w+").expect("valid regex"));

/// A part of an import's path: `price.test` in `"./price.test"`.
static PATH_PART: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\w.$-]+").expect("valid regex"));

/// The name a test file is imported by: `price.test` for `price.test.ts`.
fn import_name(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next()?;
    let (stem, _) = name.rsplit_once('.')?;
    let whole = PATH_PART.find(stem).is_some_and(|m| m.as_str() == stem);
    let is_test = stem.ends_with(".test") || stem.ends_with(".spec");
    (whole && is_test).then_some(stem)
}

/// One file while the prints are worked out.
struct Source {
    path: String,
    hash: u64,
    /// Counts for every test.
    shared: bool,
    /// The names others mention it by.
    names: Vec<String>,
    words: BTreeSet<String>,
}

impl Source {
    fn new(kind: Kind, file: TestSource) -> Source {
        let hash = fnv(&[&file.content]);
        let text = String::from_utf8_lossy(&file.content);
        let (names, shared, words) = match kind {
            Kind::CSharp if file.path.ends_with(".cs") => (
                declared(&text),
                !HAS_TESTS.is_match(&text) || FOR_ALL.is_match(&text),
                words(&WORD, &text),
            ),
            Kind::CSharp => (Vec::new(), true, BTreeSet::new()),
            Kind::Node => {
                let name = import_name(&file.path);
                let names: Vec<String> = name.into_iter().map(String::from).collect();
                let shared = names.is_empty();
                (names, shared, imported(&text))
            }
        };
        Source {
            path: file.path,
            hash,
            shared,
            names,
            words,
        }
    }
}

fn declared(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for found in DECLARED.captures_iter(text) {
        // `record struct Price`, `record class Price`: the name comes next.
        let name = found.iter().skip(1).flatten().next().map(|m| m.as_str());
        match name {
            Some("struct" | "class") => {
                let end = found.get(0).map_or(0, |m| m.end());
                names.extend(WORD.find(&text[end..]).map(|m| m.as_str().to_string()));
            }
            Some(name) => names.push(name.to_string()),
            None => {}
        }
    }
    names
}

fn words(part: &Regex, text: &str) -> BTreeSet<String> {
    part.find_iter(text)
        .map(|m| m.as_str().to_string())
        .collect()
}

/// The parts of a text that can name a file, with and without an extension.
fn imported(text: &str) -> BTreeSet<String> {
    let mut parts = words(&PATH_PART, text);
    let stems: Vec<String> = parts
        .iter()
        .filter_map(|p| p.rsplit_once('.'))
        .map(|(stem, _)| stem.to_string())
        .collect();
    parts.extend(stems);
    parts
}

/// Every file that `from` leads to through mentions, themselves included.
fn closure(from: impl IntoIterator<Item = usize>, mentions: &[BTreeSet<usize>]) -> BTreeSet<usize> {
    let mut found = BTreeSet::new();
    let mut open: Vec<usize> = from.into_iter().collect();
    while let Some(file) = open.pop() {
        if found.insert(file) {
            open.extend(&mentions[file]);
        }
    }
    found
}

/// Tests of one or more files that passed together, and their print.
pub struct Group<'t> {
    pub print: u64,
    pub tests: Vec<&'t String>,
}

impl Prints {
    /// `setup` is what else decides the tests: build settings and filters.
    pub fn new(kind: Kind, files: Vec<TestSource>, setup: &[&[u8]]) -> Prints {
        let mut sources: Vec<Source> = files.into_iter().map(|f| Source::new(kind, f)).collect();
        sources.sort_by(|a, b| a.path.cmp(&b.path));
        let mut named: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, source) in sources.iter().enumerate() {
            for name in &source.names {
                named.entry(name).or_default().push(index);
            }
        }
        let mentions: Vec<BTreeSet<usize>> = sources
            .iter()
            .map(|s| {
                let known = s.words.iter().filter_map(|w| named.get(w.as_str()));
                known.flatten().copied().collect()
            })
            .collect();
        let print = |files: &BTreeSet<usize>, first: &[&[u8]]| {
            let hashes: Vec<[u8; 8]> = files
                .iter()
                .map(|f| sources[*f].hash.to_le_bytes())
                .collect();
            let mut parts = first.to_vec();
            for (file, hash) in files.iter().zip(&hashes) {
                parts.push(sources[*file].path.as_bytes());
                parts.push(hash);
            }
            fnv(&parts)
        };
        let helpers = (0..sources.len()).filter(|i| sources[*i].shared);
        let shared = closure(helpers, &mentions);
        Prints {
            shared: print(&shared, setup),
            files: (0..sources.len())
                .map(|i| {
                    (
                        sources[i].path.clone(),
                        print(&closure([i], &mentions), &[]),
                    )
                })
                .collect(),
        }
    }

    /// `tests` by the files they are in, each group with the print of those
    /// tests as they are now. Tests whose files are not known are left out.
    pub fn groups<'t>(
        &self,
        tests: impl IntoIterator<Item = &'t String>,
        reach: &Reach,
    ) -> Vec<Group<'t>> {
        let mut by_files: BTreeMap<&Vec<String>, Vec<&'t String>> = BTreeMap::new();
        for test in tests {
            if let Some(files) = reach.files.get(test).filter(|f| !f.is_empty()) {
                by_files.entry(files).or_default().push(test);
            }
        }
        by_files
            .into_iter()
            .filter_map(|(files, tests)| {
                let print = self.of(files, &tests)?;
                Some(Group { print, tests })
            })
            .collect()
    }

    fn of(&self, files: &[String], tests: &[&String]) -> Option<u64> {
        let mut parts = vec![self.shared.to_le_bytes()];
        for file in files {
            parts.push(self.files.get(file)?.to_le_bytes());
        }
        let parts: Vec<&[u8]> = parts
            .iter()
            .map(<[u8; 8]>::as_slice)
            .chain(tests.iter().map(|t| t.as_bytes()))
            .collect();
        Some(fnv(&parts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRICE: (&str, &str) = ("t/PriceTests.cs", "class PriceTests { [Fact] void A() {} }");
    const FEE: (&str, &str) = ("t/FeeTests.cs", "class FeeTests { [Fact] void B() {} }");

    fn prints(kind: Kind, files: &[(&str, &str)]) -> Prints {
        let files = files
            .iter()
            .map(|(path, text)| TestSource {
                path: path.to_string(),
                content: text.as_bytes().to_vec(),
            })
            .collect();
        Prints::new(kind, files, &[])
    }

    /// The print of one test in `file`.
    fn print(kind: Kind, files: &[(&str, &str)], file: &str) -> u64 {
        let test = "T".to_string();
        let reach = Reach {
            files: HashMap::from([(test.clone(), vec![file.to_string()])]),
            ..Reach::default()
        };
        prints(kind, files).groups([&test], &reach)[0].print
    }

    fn price(files: &[(&str, &str)]) -> u64 {
        print(Kind::CSharp, files, PRICE.0)
    }

    #[test]
    fn a_test_file_nothing_mentions_counts_for_its_own_tests_only() {
        let before = price(&[PRICE, FEE]);
        let edited = (FEE.0, "class FeeTests { [Fact] void C() {} }");
        assert_eq!(price(&[PRICE, edited]), before);
        assert_eq!(price(&[PRICE]), before, "removed");
        let added = ("t/NewTests.cs", "class NewTests { [Theory] void D() {} }");
        assert_eq!(price(&[PRICE, FEE, added]), before);
        let own = (PRICE.0, "class PriceTests { [Fact] void Z() {} }");
        assert_ne!(price(&[own, FEE]), before);
    }

    #[test]
    fn a_helper_counts_for_every_test() {
        for helper in ["t/Data.cs", "t/data.json"] {
            assert_ne!(
                price(&[PRICE, (helper, "class Data { int A = 1; }")]),
                price(&[PRICE, (helper, "class Data { int A = 2; }")]),
                "{helper}"
            );
        }
    }

    #[test]
    fn a_test_file_others_use_counts_for_them() {
        let one = "class Base { int A = 1; } class BaseTests { [Fact] void B() {} }";
        let two = one.replace('1', "2");
        for user in [
            // Directly, through another test file, and through a helper.
            vec![(PRICE.0, "class PriceTests : Base { [Fact] void A() {} }")],
            vec![
                (PRICE.0, "class PriceTests : Middle { [Fact] void A() {} }"),
                ("t/Mid.cs", "class Middle : Base { [Fact] void M() {} }"),
            ],
            vec![PRICE, ("t/Make.cs", "class Make { Base Of() => new(); }")],
        ] {
            let with = |text| {
                let mut files = user.clone();
                files.push(("t/BaseTests.cs", text));
                price(&files)
            };
            assert_ne!(with(one), with(&two), "{user:?}");
        }
    }

    #[test]
    fn what_acts_on_tests_unnamed_counts_for_every_test() {
        for text in [
            "global using Moq; class FeeTests { [Fact] void B() {} }",
            "[assembly: Parallel] class FeeTests { [Fact] void B() {} }",
            "[CollectionDefinition(\"db\")] class Db {} class FeeTests { [Fact] void B() {} }",
            "static class E { extension(int n) { int Twice => n; } } class F { [Fact] void B() {} }",
        ] {
            let edited = format!("{text} // edited");
            assert_ne!(
                price(&[PRICE, (FEE.0, text)]),
                price(&[PRICE, (FEE.0, &edited)]),
                "{text}"
            );
        }
    }

    #[test]
    fn declared_names_are_types_and_extension_methods() {
        let text = "record struct Price(int A); delegate int Rule<T>(T a); \
                    static class X { static int Twice<T>(this T n) => 2; } enum Kind { A }";
        assert_eq!(declared(text), ["Price", "Rule", "X", "Twice", "Kind"]);
    }

    #[test]
    fn a_typescript_test_file_counts_for_the_files_that_import_it() {
        let fee = "tests/fee.test.ts";
        let print = |price: &str, fee_text: &str| {
            let files = [("tests/price.test.ts", price), (fee, fee_text)];
            print(Kind::Node, &files, "tests/price.test.ts")
        };
        assert_eq!(print("it()", "a"), print("it()", "b"));
        for import in ["import './fee.test'", "import \"../tests/fee.test.js\""] {
            assert_ne!(print(import, "a"), print(import, "b"), "{import}");
        }
        // Not named as a test: a helper.
        let helped = |text| {
            let files = [("tests/price.test.ts", "it()"), ("tests/setup.ts", text)];
            super::tests::print(Kind::Node, &files, "tests/price.test.ts")
        };
        assert_ne!(helped("a"), helped("b"));
    }

    #[test]
    fn a_groups_print_covers_which_tests_it_has() {
        let (one, two) = ("T.A".to_string(), "T.B".to_string());
        let files = vec![PRICE.0.to_string()];
        let reach = Reach {
            files: HashMap::from([(one.clone(), files.clone()), (two.clone(), files)]),
            ..Reach::default()
        };
        let prints = prints(Kind::CSharp, &[PRICE]);
        let both = prints.groups([&one, &two], &reach);
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].tests, [&one, &two]);
        assert_ne!(both[0].print, prints.groups([&one], &reach)[0].print);
        let unknown = "T.C".to_string();
        assert!(prints.groups([&unknown], &reach).is_empty());
    }
}
