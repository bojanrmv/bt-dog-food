//! Mutants: small, deliberate changes to code that a good test suite should
//! notice. Each mutant replaces one byte range of the source with other text,
//! so it can be applied on its own or compiled in next to the others.
//!
//! docs/mutation/mutators.md lists the mutators. A mutator proposes a change
//! and the expression or statement its switch goes around (its *site*); each
//! language file then moves the site where a switch is valid, or drops the
//! change when there is no such place.

mod csharp;
mod literal;
mod pattern;
mod rust;
mod statics;
mod suppress;
mod tables;
mod typescript;

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use tree_sitter::Node;

use crate::{Error, Language};

pub use statics::{members_with_changing_statics, static_fills, Fill};
pub use suppress::Suppression;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Mutant {
    /// Position in the file's list of mutants, from 0.
    pub id: usize,
    /// One of the names in [`MUTATORS`].
    pub mutator: &'static str,
    pub start_byte: usize,
    pub end_byte: usize,
    /// 1-based.
    pub line: usize,
    pub column: usize,
    /// Where the replaced text ends, 1-based and exclusive.
    pub end_line: usize,
    pub end_column: usize,
    pub original: String,
    pub replacement: String,
    /// The expression or statement the mutant's switch goes around.
    pub site_start: usize,
    pub site_end: usize,
    /// The site is a statement, switched with `if`/`else` instead of `?:`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub statement: bool,
    /// The mutant only changes the value of the condition at its site, and
    /// is switched by combining that value with the switch (the condition
    /// is still evaluated once, with what it declares).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<Condition>,
    /// The site holds a string spanning lines or a preprocessor line, so the
    /// mutated copy keeps its line breaks (C#: between `#line` directives
    /// that keep every line's number; TypeScript: as `\n` in the template).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub multiline: bool,
    /// What the site needs in front of it to be an expression, in both arms
    /// of the switch: `new int[]` for the `{ 1, 2 }` of `int[] a = { 1, 2 }`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// Why the mutant is not tested: a `dgf-disable` comment, an ignored
    /// method, `[ExcludeFromCodeCoverage]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignored: Option<String>,
    /// A comparison of dates or times: a surviving boundary mutant here is
    /// the off-by-one-day bug, and only a test that pins the boundary may
    /// excuse it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub boundary_risk: bool,
    /// The original and the mutated expression at the site can both be
    /// worked out without side effects, so a run without mutants can tell
    /// whether the mutant ever changes a value ([`schemata_probed`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub probe: bool,
}

impl Mutant {
    /// The source with only this mutant applied.
    pub fn apply(&self, source: &str) -> String {
        let mut text = String::with_capacity(source.len() + self.replacement.len());
        text.push_str(&source[..self.start_byte]);
        text.push_str(&self.replacement);
        text.push_str(&source[self.end_byte..]);
        text
    }
}

/// What a condition-value mutant makes of its condition `c`: `false` is
/// switched as `(c) && !on`, `true` as `(c) || on`, `negated` as `(c) != on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Condition {
    False,
    True,
    Negated,
}

/// How many mutators run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Basic,
    #[default]
    Standard,
    Advanced,
}

impl std::str::FromStr for Level {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text.to_ascii_lowercase().as_str() {
            "basic" => Ok(Level::Basic),
            "standard" => Ok(Level::Standard),
            "advanced" => Ok(Level::Advanced),
            _ => Err(format!(
                "unknown mutation level {text:?}: use basic, standard or advanced"
            )),
        }
    }
}

/// One kind of mutation.
#[derive(Debug, Serialize)]
pub struct MutatorInfo {
    pub name: &'static str,
    pub level: Level,
    pub example: &'static str,
}

const fn info(name: &'static str, level: Level, example: &'static str) -> MutatorInfo {
    MutatorInfo {
        name,
        level,
        example,
    }
}

/// Every mutator.
pub const MUTATORS: &[MutatorInfo] = &[
    info("arithmetic", Level::Basic, "a + b -> a - b"),
    info("relational", Level::Basic, "a < b -> a <= b, a > b"),
    info(
        "equality",
        Level::Basic,
        "a == b -> a != b; x is T -> x is not T",
    ),
    info("logical", Level::Basic, "a && b -> a || b"),
    info("bitwise", Level::Basic, "a & b -> a | b; a << 1 -> a >> 1"),
    info("block", Level::Basic, "{ ... } -> {}"),
    info("nullcoalescing", Level::Basic, "a ?? b -> a, b, b ?? a"),
    info("statement", Level::Standard, "Save(); -> ;"),
    info("boolean", Level::Standard, "true -> false"),
    info("negation", Level::Standard, "!a -> a"),
    info("negate", Level::Standard, "if (a) -> if (!(a))"),
    info("condition", Level::Standard, "if (a) -> if (false)"),
    info("unary", Level::Standard, "-a -> +a"),
    info("update", Level::Standard, "i++ -> i--"),
    info("assignment", Level::Standard, "a += b -> a -= b"),
    info("checked", Level::Standard, "checked(a + b) -> a + b"),
    info("linq", Level::Standard, "xs.First() -> xs.FirstOrDefault()"),
    info("string", Level::Standard, "\"a\" -> \"\""),
    info(
        "initializer",
        Level::Standard,
        "new T { A = 1 } -> new T { }",
    ),
    info(
        "conditional",
        Level::Standard,
        "c ? a : b -> (true ? a : b)",
    ),
    info("array", Level::Standard, "[a, b] -> []"),
    info("object", Level::Standard, "{ a: 1 } -> {}"),
    info("arrow", Level::Standard, "() => a -> () => undefined"),
    info("optional", Level::Standard, "a?.b -> a.b"),
    info("method", Level::Standard, "s.trim() -> s"),
    info("call", Level::Standard, "save(); -> ;"),
    info("math", Level::Advanced, "Math.Floor(x) -> Math.Ceiling(x)"),
    info(
        "stringmethod",
        Level::Advanced,
        "s.StartsWith(x) -> s.EndsWith(x)",
    ),
    info("collection", Level::Advanced, "[a, b] -> []"),
    info(
        "regex",
        Level::Advanced,
        r#"new Regex("^a+$") -> new Regex("a+$"), /^a+$/ -> /^a$/"#,
    ),
];

/// Mutators whose level differs in TypeScript and JavaScript: regex
/// literals are common there, and cheap to test.
const JAVASCRIPT_LEVELS: &[(&str, Level)] = &[("regex", Level::Standard)];

/// The mutator called `name`.
pub fn mutator(name: &str) -> Option<&'static MutatorInfo> {
    MUTATORS.iter().find(|m| m.name == name)
}

/// Whether `name` (any case, or `all`) refers to the mutator `mutator`.
pub fn names(name: &str, mutator: &str) -> bool {
    let name = name.trim();
    name.eq_ignore_ascii_case("all") || name.eq_ignore_ascii_case(mutator)
}

/// Whether `name` refers to any mutator.
pub fn is_known(name: &str) -> bool {
    MUTATORS.iter().any(|m| names(name, m.name))
}

/// What to mutate.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub level: Level,
    /// Mutator names not to make at all.
    pub ignore_mutators: Vec<String>,
    /// Calls left alone with everything inside them: `*Log*`, `ToString`,
    /// `Console.WriteLine`.
    pub ignore_methods: Vec<String>,
}

/// A file's mutants and the `dgf-disable` comments in it.
#[derive(Debug, Default)]
pub struct Mutations {
    pub mutants: Vec<Mutant>,
    pub suppressions: Vec<Suppression>,
}

/// Every mutant in `source` with the default settings, in source order.
pub fn mutants(source: &str, language: Language) -> Result<Vec<Mutant>, Error> {
    Ok(mutate(source, language, &Settings::default())?.mutants)
}

/// Every mutant in `source`, in source order. Mutants a comment, an ignored
/// method or an attribute turns off are kept with `ignored` set.
pub fn mutate(source: &str, language: Language, settings: &Settings) -> Result<Mutations, Error> {
    crate::guarded("<memory>", || mutate_unguarded(source, language, settings))
}

fn mutate_unguarded(
    source: &str,
    language: Language,
    settings: &Settings,
) -> Result<Mutations, Error> {
    let tree = crate::parse(source, language, "<memory>")?;
    let src = source.as_bytes();
    let rules = rules(language);
    let mut found = Vec::new();
    walk(tree.root_node(), &mut |node| {
        if node.is_named() && !node.has_error() {
            rules.collect(node, src, &mut found);
        }
    });
    found.retain(|f| wanted(f.mutator, settings, language));
    let methods = MethodFilter::new(&settings.ignore_methods)?;
    let mut mutants: Vec<Mutant> = found
        .iter()
        .filter_map(|f| {
            let site = rules.place(f, src)?;
            let mut mutant = f.mutant(site, src);
            mutant.ignored = rules.ignored(f, src, &methods);
            mutant.boundary_risk = rules.boundary_risk(f, src);
            mutant.probe = rules.probe(f, &site, src);
            Some(mutant)
        })
        .collect();
    drop_crossing(&mut mutants);
    let suppressions = suppress::apply(&tree, source, &mut mutants)?;
    drop_covering(&mut mutants, rules.drops_when_covering());
    mutants.sort_by_key(|m| (m.start_byte, m.end_byte));
    for (id, mutant) in mutants.iter_mut().enumerate() {
        mutant.id = id;
    }
    Ok(Mutations {
        mutants,
        suppressions,
    })
}

fn wanted(mutator: &str, settings: &Settings, language: Language) -> bool {
    let javascript = !matches!(language, Language::CSharp | Language::Rust);
    let own = JAVASCRIPT_LEVELS
        .iter()
        .find(|(name, _)| javascript && *name == mutator)
        .map(|(_, level)| *level);
    let level = own.unwrap_or_else(|| self::mutator(mutator).map_or(Level::Basic, |m| m.level));
    level <= settings.level && !settings.ignore_mutators.iter().any(|n| names(n, mutator))
}

/// Calls each node in `root`'s tree, parents before children.
fn walk<'t>(root: Node<'t>, visit: &mut dyn FnMut(Node<'t>)) {
    let mut cursor = root.walk();
    loop {
        visit(cursor.node());
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

/// What one language contributes: which nodes make which mutants, where
/// their switches can go, and which are turned off.
trait Rules {
    fn collect<'t>(&self, node: Node<'t>, src: &[u8], found: &mut Vec<Found<'t>>);
    /// The site, adjusted to a place that takes a switch; `None` drops the mutant.
    fn place(&self, found: &Found, src: &[u8]) -> Option<Site>;
    fn ignored(&self, found: &Found, src: &[u8], methods: &MethodFilter) -> Option<String>;
    /// Whether the mutant moves a date or time boundary.
    fn boundary_risk(&self, _found: &Found, _src: &[u8]) -> bool {
        false
    }
    /// Whether the switch at `site` can also work out the mutated value
    /// without side effects (see [`Mutant::probe`]).
    fn probe(&self, _found: &Found, _site: &Site, _src: &[u8]) -> bool {
        false
    }
    /// The mutator that is only worth a test when no other active mutant is
    /// inside it.
    fn drops_when_covering(&self) -> &'static str {
        "block"
    }
}

fn rules(language: Language) -> &'static dyn Rules {
    match language {
        Language::CSharp => &csharp::CSharp,
        Language::Rust => &rust::Rust,
        _ => &typescript::TypeScript,
    }
}

/// A change a mutator proposes, before it is placed.
struct Found<'t> {
    mutator: &'static str,
    /// What the change is about: suppressions,
    /// ignored methods and placement look at it.
    node: Node<'t>,
    /// The bytes replaced.
    start: usize,
    end: usize,
    replacement: String,
    /// Where the switch goes before placement moves it.
    site: Site,
    /// The node `site` belongs to.
    site_node: Node<'t>,
    /// See [`Mutant::prefix`].
    prefix: Option<String>,
}

/// Where a switch goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Site {
    start: usize,
    end: usize,
    statement: bool,
    condition: Option<Condition>,
    multiline: bool,
}

impl Site {
    fn of(node: Node) -> Site {
        Site {
            start: node.start_byte(),
            end: node.end_byte(),
            statement: false,
            condition: None,
            multiline: false,
        }
    }

    fn statement(node: Node) -> Site {
        Site {
            statement: true,
            ..Site::of(node)
        }
    }
}

impl<'t> Found<'t> {
    /// A change of `node` itself, switched where `node` is.
    fn new(mutator: &'static str, node: Node<'t>, replacement: impl Into<String>) -> Self {
        Found::part(mutator, node, node, replacement)
    }

    /// A change of `part` (an operator, a name) inside `node`, switched where
    /// `node` is.
    fn part(
        mutator: &'static str,
        node: Node<'t>,
        part: Node<'t>,
        replacement: impl Into<String>,
    ) -> Self {
        Found {
            mutator,
            node,
            start: part.start_byte(),
            end: part.end_byte(),
            replacement: replacement.into(),
            site: Site::of(node),
            site_node: node,
            prefix: None,
        }
    }

    /// Switched as a statement.
    fn switched_as_statement(mut self) -> Self {
        self.site.statement = true;
        self
    }

    fn mutant(&self, site: Site, src: &[u8]) -> Mutant {
        let (line, column) = position(src, self.start);
        let (end_line, end_column) = position(src, self.end);
        Mutant {
            id: 0,
            mutator: self.mutator,
            start_byte: self.start,
            end_byte: self.end,
            line,
            column,
            end_line,
            end_column,
            original: String::from_utf8_lossy(&src[self.start..self.end]).into_owned(),
            replacement: self.replacement.clone(),
            site_start: site.start,
            site_end: site.end,
            statement: site.statement,
            condition: site.condition,
            multiline: site.multiline,
            prefix: self.prefix.clone(),
            ignored: None,
            boundary_risk: false,
            probe: false,
        }
    }
}

/// 1-based line and column (in bytes) of `byte`.
fn position(src: &[u8], byte: usize) -> (usize, usize) {
    let before = &src[..byte];
    let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
    let column = byte
        - before
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |p| p + 1)
        + 1;
    (line, column)
}

fn text<'s>(node: Node, src: &'s [u8]) -> &'s str {
    node.utf8_text(src).unwrap_or_default()
}

/// Two switches can nest but not cross: a mutant whose site overlaps
/// another site only in part is dropped.
fn drop_crossing(mutants: &mut Vec<Mutant>) {
    let sites: Vec<(usize, usize)> = mutants.iter().map(|m| (m.site_start, m.site_end)).collect();
    let crosses = |a: (usize, usize), b: (usize, usize)| {
        (a.0 < b.0 && b.0 < a.1 && a.1 < b.1) || (b.0 < a.0 && a.0 < b.1 && b.1 < a.1)
    };
    mutants.retain(|m| {
        let own = (m.site_start, m.site_end);
        !sites.iter().any(|&other| crosses(own, other))
    });
}

/// Removing a block (`mutator`) is only worth a
/// test when no other active mutant is inside it.
fn drop_covering(mutants: &mut Vec<Mutant>, mutator: &str) {
    let active: Vec<(usize, usize, &'static str)> = mutants
        .iter()
        .filter(|m| m.ignored.is_none())
        .map(|m| (m.start_byte, m.end_byte, m.mutator))
        .collect();
    mutants.retain(|m| {
        m.mutator != mutator
            || !active.iter().any(|&(start, end, other)| {
                (other != mutator || (start, end) != (m.start_byte, m.end_byte))
                    && m.start_byte <= start
                    && end <= m.end_byte
            })
    });
}

/// `ignore_methods`: `*` stays within one name
/// part, any qualifier may come first, generic arguments are optional, and
/// case does not matter.
pub struct MethodFilter {
    patterns: Vec<regex::Regex>,
}

impl MethodFilter {
    pub fn new(patterns: &[String]) -> Result<MethodFilter, Error> {
        let patterns = patterns
            .iter()
            .map(|p| {
                let body = regex::escape(p.trim()).replace(r"\*", "[^.]*");
                regex::RegexBuilder::new(&format!(r"^(?:[^.]*\.)*{body}(<[^>]*>)?$"))
                    .case_insensitive(true)
                    .build()
                    .map_err(|err| Error::Settings(format!("ignore_methods {p:?}: {err}")))
            })
            .collect::<Result<_, _>>()?;
        Ok(MethodFilter { patterns })
    }

    fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Whether a call written `name` (no spaces or comments) is ignored.
    fn matches(&self, name: &str) -> bool {
        self.patterns.iter().any(|p| p.is_match(name))
    }
}

/// `node`'s text without whitespace and comments, as Roslyn prints a node
/// without trivia.
fn compact(node: Node, src: &[u8]) -> String {
    let mut out = String::new();
    walk(node, &mut |n| {
        if n.child_count() == 0 && !n.kind().contains("comment") {
            out.push_str(text(n, src));
        }
    });
    out
}

/// Rewrites `source` so that every given mutant can be switched on while the
/// program runs: each mutated expression becomes
/// `(SWITCH ? (mutated) : (original))` and each mutated statement
/// `{if (SWITCH) {mutated} else {original}}`, nested where sites nest, with
/// `switch(id)` giving the condition. Only one mutant is meant to be active at
/// a time, so the mutated branch uses the plain original text. That copy goes
/// on one line, with comments blanked, so every line keeps its number for
/// compiler errors.
pub fn schemata(
    source: &str,
    language: Language,
    mutants: &[&Mutant],
    switch: &dyn Fn(usize) -> String,
) -> String {
    schemata_typed(source, language, mutants, switch, false)
}

/// [`schemata`] for C#, where each site of [`Mutant::probe`] mutants also
/// works out their values in a run without mutants: the original becomes
/// `(C.Probing ? C.Check(original, id, mutated, ...) : original)`, with `C`
/// the class `probe` names. `Check` returns the original's value and notes
/// each mutant whose value differs; only one arm runs, so the original is
/// still evaluated once.
///
/// A mutant in a table of constants (see `tables`) is switched where the
/// field is read: `C.Held<T>` keeps its value, and `C.Among(first, last)`
/// tells which of the field's mutants is on.
pub fn schemata_probed(
    source: &str,
    mutants: &[&Mutant],
    switch: &dyn Fn(usize) -> String,
    probe: &str,
) -> String {
    let tables = switched_tables(source, mutants);
    let blank = without_comments(source, Language::CSharp);
    let rewrite = Rewrite {
        source,
        blank: &blank,
        mutants,
        switch,
        csharp: true,
        typed: false,
        probe: Some(probe),
        tails: HashSet::new(),
        pins: HashMap::new(),
        tables,
    };
    let in_table = |&(start, _): &(usize, usize)| {
        rewrite
            .tables
            .values()
            .any(|t| t.declaration.contains(&start))
    };
    let mut sites: Vec<(usize, usize)> = mutants
        .iter()
        .flat_map(|m| [Some((m.site_start, m.site_end)), rewrite.probe_site(m)])
        .flatten()
        .filter(|site| !in_table(site))
        .chain(rewrite.tables.keys().copied())
        .collect();
    sites.sort_by_key(|&(start, end)| (start, std::cmp::Reverse(end)));
    sites.dedup();
    rewrite.render(0, source.len(), &sites)
}

/// The tables with mutants, by where they are. One with a mutant on several
/// lines keeps its switches in place.
fn switched_tables(source: &str, mutants: &[&Mutant]) -> HashMap<(usize, usize), tables::Table> {
    let Ok(tree) = crate::parse(source, Language::CSharp, "<memory>") else {
        return HashMap::new();
    };
    tables::tables(tree.root_node(), source.as_bytes())
        .into_iter()
        .filter(|table| {
            let mut of_table = mutants
                .iter()
                .filter(|m| table.declaration.contains(&m.site_start))
                .peekable();
            of_table.peek().is_some() && of_table.all(|m| !m.multiline)
        })
        .map(|table| ((table.declaration.start, table.declaration.end), table))
        .collect()
}

/// Most mutants one `Check` call compares.
const PROBED: usize = 4;

/// [`schemata`] for a TypeScript file (not JavaScript): the mutated branch
/// of a `?:` switch is `(mutated) as never`, so the switch has the
/// original's type (`never | T` is `T`). Without it, a mutant that changes
/// a type, such as an arrow returning `undefined` in a factory whose return
/// type callers infer, would change what the unmutated tests type-check against.
/// For the same reason the mutated branch of a statement that ends a
/// function's body ends with `return undefined as never;`: falling off the
/// end returns `undefined` too, but would add `undefined` to the return type
/// the function's callers infer, which an Angular template checks even in a
/// file whose own errors are off.
///
/// A switch also changes types by where it is: `c ? a : b` no longer narrows
/// `a` once `c` is itself a switch, so the function it is in would return a
/// wider type with no mutant on. A function whose return type is inferred
/// therefore keeps an untouched copy of its body that gives the type and
/// never runs (see [`pins`]).
pub fn schemata_typed(
    source: &str,
    language: Language,
    mutants: &[&Mutant],
    switch: &dyn Fn(usize) -> String,
    typed: bool,
) -> String {
    let mut sites: Vec<(usize, usize)> =
        mutants.iter().map(|m| (m.site_start, m.site_end)).collect();
    let (tails, pins) = if typed {
        (
            tails(source, language, mutants),
            pins(source, language, &sites),
        )
    } else {
        (HashSet::new(), HashMap::new())
    };
    sites.extend(pins.keys());
    sites.sort_by_key(|&(start, end)| (start, std::cmp::Reverse(end)));
    sites.dedup();
    let blank = without_comments(source, language);
    let rewrite = Rewrite {
        source,
        blank: &blank,
        mutants,
        switch,
        csharp: language == Language::CSharp,
        typed,
        probe: None,
        tails,
        pins,
        tables: HashMap::new(),
    };
    rewrite.render(0, source.len(), &sites)
}

/// The name of the function, in the helper every mutated TypeScript file
/// gets, that is always true: the copy of a body that runs is on its side.
pub const TYPED_SWITCH: &str = "__dgfRuns";

/// The name of the function in that helper that says it never returns, and does:
/// after it the compiler takes nothing from the mutated branch of a statement, so
/// a property without a type that a constructor assigns keeps the type of the
/// assignment when a mutant leaves it out.
const TYPED_END: &str = "__dgfEnd";

/// A function body that keeps its type (see [`pins`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pin {
    /// A block; else the expression an arrow function returns.
    block: bool,
    is_async: bool,
}

/// The bodies of the TypeScript functions that get a copy of themselves for
/// their type, by where they are: a function with a site of `sites` in it
/// whose return type is inferred, the outermost such one. The body becomes
///
/// ```text
/// {return (__dgfRuns() ? (() => {body with switches})() as never : (() => {body})());}
/// ```
///
/// (or, for an arrow's expression, `(__dgfRuns() ? (switched) as never :
/// (original))`): the first side is what runs, and the second, which never
/// does, is all the compiler takes the type from, with what the place
/// expects of it. Not pinned: a function that says its return type, one that
/// returns nothing, a constructor, a setter, a generator, and one that may
/// get its type predicate (`x is T`) from the way its only `return` reads
/// (see [`may_infer_predicate`]).
fn pins(
    source: &str,
    language: Language,
    sites: &[(usize, usize)],
) -> HashMap<(usize, usize), Pin> {
    let mut found = HashMap::new();
    let Ok(tree) = crate::parse(source, language, "<memory>") else {
        return found;
    };
    let src = source.as_bytes();
    let mut open = vec![tree.root_node()];
    while let Some(node) = open.pop() {
        if let Some((body, pin)) = pin_of(node, src, sites) {
            found.insert((body.start_byte(), body.end_byte()), pin);
            continue;
        }
        let mut cursor = node.walk();
        open.extend(node.children(&mut cursor));
    }
    found
}

/// The body of `node` and how to pin it, when `node` is a function to pin.
fn pin_of<'t>(node: Node<'t>, src: &[u8], sites: &[(usize, usize)]) -> Option<(Node<'t>, Pin)> {
    let body = inferred_body(node, src)?;
    let has_site = sites
        .iter()
        .any(|&(start, end)| body.start_byte() <= start && end <= body.end_byte());
    let pin = Pin {
        block: body.kind() == "statement_block",
        is_async: has_mark(node, "async"),
    };
    (has_site && can_pin(node, body, pin)).then_some((body, pin))
}

/// The body of a function that returns a value of a type the compiler
/// infers: not one that says its return type, a constructor, a setter or a
/// generator.
fn inferred_body<'t>(node: Node<'t>, src: &[u8]) -> Option<Node<'t>> {
    let inferred =
        FUNCTIONS.contains(&node.kind()) && node.child_by_field_name("return_type").is_none();
    let generator = node.kind().starts_with("generator") || has_mark(node, "*");
    node.child_by_field_name("body")
        .filter(|_| inferred && !generator && returns_values(node, src))
}

/// Whether `node` has a child of kind `mark`, such as `async` or `*`.
fn has_mark(node: Node, mark: &str) -> bool {
    let mut cursor = node.walk();
    let found = node.children(&mut cursor).any(|c| c.kind() == mark);
    found
}

/// Whether a copy of `body` can give `function` its type: it returns
/// something, its `return` does not have to stay as written, and it goes on
/// one line.
fn can_pin(function: Node, body: Node, pin: Pin) -> bool {
    let returns_nothing = pin.block && returns(body).is_empty();
    !returns_nothing && !may_infer_predicate(function, body) && !holds_tagged_lines(body)
}

/// The `return` statements of `body` itself, not of the functions in it.
fn returns(body: Node) -> Vec<Node> {
    let mut found = Vec::new();
    let mut open = vec![body];
    while let Some(node) = open.pop() {
        if node.kind() == "return_statement" {
            found.push(node);
        }
        let mut cursor = node.walk();
        open.extend(
            node.children(&mut cursor)
                .filter(|c| !FUNCTIONS.contains(&c.kind())),
        );
    }
    found
}

/// Whether TypeScript may read a type predicate (`x is T`) off `function`:
/// it has a parameter, and all it returns is one expression that can narrow
/// one (a comparison, a call, a name, `!`). Such a function has to keep its
/// `return` as it is.
fn may_infer_predicate(function: Node, body: Node) -> bool {
    takes_parameters(function)
        && only_returned(body).is_some_and(|returned| {
            matches!(
                returned.kind(),
                "binary_expression"
                    | "unary_expression"
                    | "call_expression"
                    | "identifier"
                    | "member_expression"
                    | "non_null_expression"
            )
        })
}

/// Whether `function` has a parameter: `(a) => ...`, `a => ...`, `f(a) {}`.
fn takes_parameters(function: Node) -> bool {
    ["parameters", "parameter"].iter().any(|field| {
        function
            .child_by_field_name(field)
            .is_some_and(|p| p.kind() != "formal_parameters" || p.named_child_count() > 0)
    })
}

/// The one expression `body` returns, without parentheses around it: an
/// arrow's expression, or what the only `return` of a block gives.
fn only_returned(body: Node) -> Option<Node> {
    let mut returned = if body.kind() == "statement_block" {
        match returns(body).as_slice() {
            [only] => only.named_child(0)?,
            _ => return None,
        }
    } else {
        body
    };
    while returned.kind() == "parenthesized_expression" {
        returned = returned.named_child(0)?;
    }
    Some(returned)
}

/// A tagged template that spans lines cannot go on one line as it is.
fn holds_tagged_lines(body: Node) -> bool {
    let mut holds = false;
    walk(body, &mut |n| {
        holds |= n.kind() == "template_string"
            && n.start_position().row != n.end_position().row
            && is_tagged(n);
    });
    holds
}

/// The statement sites after which their function returns: its whole body,
/// or the body's last statement. Not in constructors and setters, which
/// cannot return a value.
fn tails(source: &str, language: Language, mutants: &[&Mutant]) -> HashSet<(usize, usize)> {
    let Ok(tree) = crate::parse(source, language, "<memory>") else {
        return HashSet::new();
    };
    let root = tree.root_node();
    mutants
        .iter()
        .filter(|m| m.statement)
        .map(|m| (m.site_start, m.site_end))
        .filter(|&(start, end)| {
            root.descendant_for_byte_range(start, end)
                .and_then(|node| statement_at(node, start, end))
                .is_some_and(|node| ends_function(node, source.as_bytes()))
        })
        .collect()
}

/// The outermost node that spans exactly `start..end`.
fn statement_at(mut node: Node, start: usize, end: usize) -> Option<Node> {
    let spans = |n: &Node| n.start_byte() == start && n.end_byte() == end;
    if !spans(&node) {
        return None;
    }
    while let Some(parent) = node.parent().filter(spans) {
        node = parent;
    }
    Some(node)
}

/// TypeScript function kinds whose body is a block.
const FUNCTIONS: &[&str] = &[
    "function_declaration",
    "function_expression",
    "function",
    "arrow_function",
    "method_definition",
    "generator_function_declaration",
    "generator_function",
];

/// Whether `node` is a function's body block, or the last statement in one.
fn ends_function(node: Node, src: &[u8]) -> bool {
    let body = if is_function_body(node) {
        Some(node)
    } else {
        body_ended_by(node)
    };
    body.and_then(|b| b.parent())
        .is_some_and(|f| returns_values(f, src))
}

/// The function body whose last statement is `node`.
fn body_ended_by(node: Node) -> Option<Node> {
    let body = node.parent().filter(|p| is_function_body(*p))?;
    let mut cursor = body.walk();
    let last = body
        .named_children(&mut cursor)
        .filter(|c| !c.kind().contains("comment"))
        .last();
    (last == Some(node)).then_some(body)
}

fn is_function_body(block: Node) -> bool {
    block.kind() == "statement_block"
        && block.parent().is_some_and(|f| {
            FUNCTIONS.contains(&f.kind()) && f.child_by_field_name("body") == Some(block)
        })
}

/// A function that may return a value: not a constructor or a setter.
fn returns_values(function: Node, src: &[u8]) -> bool {
    if function.kind() != "method_definition" {
        return true;
    }
    let name = function
        .child_by_field_name("name")
        .and_then(|n| n.utf8_text(src).ok());
    let mut cursor = function.walk();
    let setter = function.children(&mut cursor).any(|c| c.kind() == "set");
    name != Some("constructor") && !setter
}

/// `source` ready to be put on one line, byte for byte the same length:
/// comments become spaces, and in JavaScript the line break after a
/// statement that ends without `;` becomes one, since nothing else would
/// end it on a single line.
fn without_comments(source: &str, language: Language) -> String {
    let Ok(tree) = crate::parse(source, language, "<memory>") else {
        return source.to_string();
    };
    let mut bytes = source.as_bytes().to_vec();
    let javascript = !matches!(language, Language::CSharp | Language::Rust);
    let mut open_ends = Vec::new();
    let mut templates = Vec::new();
    walk(tree.root_node(), &mut |node| {
        if node.kind().contains("comment") {
            blank(&mut bytes[node.start_byte()..node.end_byte()]);
        } else if javascript {
            line_ends(node, &mut open_ends, &mut templates);
        }
    });
    for template in templates {
        mark_line_breaks(&mut bytes, template);
    }
    for end in open_ends {
        let rest = &bytes[end..];
        let next = rest
            .iter()
            .position(|b| !b.is_ascii_whitespace() || matches!(b, b'\n' | b'\r'));
        if let Some(offset) = next.filter(|&o| matches!(rest[o], b'\n' | b'\r')) {
            bytes[end + offset] = b';';
        }
    }
    // Only ASCII bytes were replaced, by ASCII bytes.
    String::from_utf8(bytes).unwrap_or_else(|_| source.to_string())
}

/// Where a JavaScript line break matters on one line: a statement that ends
/// without `;`, and an untagged template string.
fn line_ends<'t>(node: Node<'t>, open_ends: &mut Vec<usize>, templates: &mut Vec<Node<'t>>) {
    if needs_semicolon(node) {
        open_ends.push(node.end_byte());
    } else if node.kind() == "template_string" && !is_tagged(node) {
        templates.push(node);
    }
}

/// A line break inside a JavaScript template string, as `without_comments`
/// marks it: `\n` (and a lone `\r`) become [`TEMPLATE_LF`], the `\r` of
/// `\r\n` becomes [`TEMPLATE_CR`]. A template's line break means `\n`
/// whatever the file uses, so a copy writes it as that escape.
const TEMPLATE_LF: char = '\u{1}';
const TEMPLATE_CR: char = '\u{2}';

/// `` String.raw`...` `` sees its text as written: a line break cannot
/// become `\n` there.
pub(super) fn is_tagged(template: Node) -> bool {
    template.parent().is_some_and(|p| {
        p.kind() == "call_expression" && p.child_by_field_name("arguments") == Some(template)
    })
}

/// Marks the line breaks of `template`'s text, not of its `${...}` parts.
fn mark_line_breaks(bytes: &mut [u8], template: Node) {
    let mut cursor = template.walk();
    let holes: Vec<(usize, usize)> = template
        .named_children(&mut cursor)
        .filter(|c| c.kind() == "template_substitution")
        .map(|c| (c.start_byte(), c.end_byte()))
        .collect();
    for i in template.start_byte()..template.end_byte() {
        if holes.iter().any(|&(s, e)| (s..e).contains(&i)) {
            continue;
        }
        let crlf = bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n');
        bytes[i] = match bytes[i] {
            b'\r' if crlf => TEMPLATE_CR as u8,
            b'\r' | b'\n' => TEMPLATE_LF as u8,
            other => other,
        };
    }
}

/// JavaScript statements that end with `;`, written or inserted.
const ENDS_WITH_SEMICOLON: &[&str] = &[
    "expression_statement",
    "lexical_declaration",
    "variable_declaration",
    "return_statement",
    "throw_statement",
    "break_statement",
    "continue_statement",
    "debugger_statement",
    "do_statement",
    "public_field_definition",
];

/// Spaces for every byte but line breaks.
fn blank(bytes: &mut [u8]) {
    for b in bytes {
        if *b != b'\n' && *b != b'\r' {
            *b = b' ';
        }
    }
}

fn needs_semicolon(node: Node) -> bool {
    ENDS_WITH_SEMICOLON.contains(&node.kind()) && !ends_with_semicolon(node)
}

fn ends_with_semicolon(node: Node) -> bool {
    node.child(node.child_count().saturating_sub(1))
        .is_some_and(|last| last.kind() == ";" && last.end_byte() > last.start_byte())
}

impl Rewrite<'_> {
    /// The mutated copy next to the original: `?:` for an expression,
    /// `if`/`else` for a statement.
    fn copied(&self, m: &Mutant, start: usize, end: usize, switch: &str, text: &str) -> String {
        let copy = format!(
            "{}{}{}{}",
            m.prefix
                .as_deref()
                .map_or(String::new(), |p| format!("{p} ")),
            &self.blank[start..m.start_byte],
            m.replacement,
            &self.blank[m.end_byte..end]
        );
        let mutated = self.on_lines(m, start, copy);
        if m.statement {
            let end = if self.tails.contains(&(start, end)) {
                ";return undefined as never;".to_string()
            } else if self.typed {
                format!(";{TYPED_END}();")
            } else {
                String::new()
            };
            format!("{{if ({switch}) {{{mutated}{end}}} else {{{text}}}}}")
        } else {
            let cast = if self.typed { " as never" } else { "" };
            format!("({switch} ? ({mutated}){cast} : ({text}))")
        }
    }

    /// `text`, the original at `start..end`, with the values of the site's
    /// probed mutants worked out next to it in a run without mutants.
    fn probed(&self, class: &str, start: usize, end: usize, text: String) -> String {
        let probed: Vec<&&Mutant> = self
            .mutants
            .iter()
            .filter(|m| self.probe_site(m) == Some((start, end)))
            .take(PROBED)
            .collect();
        if probed.is_empty() || self.at(start, end).any(|m| m.prefix.is_some()) {
            return text;
        }
        if let [one] = probed.as_slice() {
            if one.mutator == "nullcoalescing" {
                return once(
                    class,
                    &format!("{class}.Filled(({text}), {})", one.id),
                    &text,
                );
            }
        }
        let original = watched(class, &probed, &text);
        let guard = match text.contains('\n') {
            true => format!("{class}.Probing && "),
            false => String::new(),
        };
        let compared: String = probed
            .iter()
            .map(|m| {
                let copy = format!(
                    "{}{}{}",
                    &self.blank[start..m.start_byte],
                    m.replacement,
                    &self.blank[m.end_byte..end]
                );
                format!(", {}, {guard}({})", m.id, copy.replace(['\r', '\n'], " "))
            })
            .collect();
        once(
            class,
            &format!("{class}.Check({original}{compared})"),
            &text,
        )
    }

    /// Where the value of `m` is checked: its site, the condition of a `?:`,
    /// or the left side of a `??`.
    fn probe_site(&self, m: &Mutant) -> Option<(usize, usize)> {
        if !m.probe {
            return None;
        }
        match m.mutator {
            "conditional" => Some((m.start_byte, m.end_byte)),
            "nullcoalescing" => {
                let end = m.start_byte + m.replacement.len();
                let rest = self.source.get(end..)?;
                let left = rest.trim_start().starts_with("??");
                left.then_some((m.start_byte, end))
            }
            _ => checkable(m).then_some((m.site_start, m.site_end)),
        }
    }

    /// The copy on the lines it takes: one, or, for a multi-line C# copy,
    /// its own lines between `#line` directives that give them, and the
    /// original after them, the site's line numbers. In TypeScript a line
    /// break in a template string is marked (see `without_comments`) and
    /// becomes `\n`.
    fn on_lines(&self, m: &Mutant, start: usize, copy: String) -> String {
        if m.multiline && self.csharp {
            let line = position(self.source.as_bytes(), start).0;
            return format!("\n#line {line}\n{copy}\n#line {line}\n");
        }
        one_line(&copy)
    }
}

/// A copy of TypeScript code (see `without_comments`) on one line: a line
/// break in a template string becomes `\n`, any other a space.
fn one_line(copy: &str) -> String {
    copy.replace(TEMPLATE_CR, "")
        .replace(TEMPLATE_LF, "\\n")
        .replace(['\r', '\n'], " ")
}

struct Rewrite<'a> {
    source: &'a str,
    blank: &'a str,
    mutants: &'a [&'a Mutant],
    switch: &'a dyn Fn(usize) -> String,
    csharp: bool,
    /// TypeScript, where the mutated branch keeps the original's type.
    typed: bool,
    /// C#: the class whose `Probing` and `Check` work out probed mutants.
    probe: Option<&'a str>,
    /// TypeScript statement sites that end their function (see [`tails`]).
    tails: HashSet<(usize, usize)>,
    /// TypeScript function bodies that keep their type (see [`pins`]).
    pins: HashMap<(usize, usize), Pin>,
    /// C# fields whose mutants are switched where the field is read.
    tables: HashMap<(usize, usize), tables::Table>,
}

impl Rewrite<'_> {
    /// `start..end` with every top-level site in `sites` wrapped.
    fn render(&self, start: usize, end: usize, sites: &[(usize, usize)]) -> String {
        let mut out = String::new();
        let mut position = start;
        let mut index = 0;
        while index < sites.len() {
            let (site_start, site_end) = sites[index];
            let inner = sites[index + 1..]
                .iter()
                .take_while(|(s, _)| *s < site_end)
                .count();
            out.push_str(&self.source[position..site_start]);
            out.push_str(&self.wrap(site_start, site_end, &sites[index + 1..index + 1 + inner]));
            position = site_end;
            index += 1 + inner;
        }
        out.push_str(&self.source[position..end]);
        out
    }

    fn wrap(&self, start: usize, end: usize, inner: &[(usize, usize)]) -> String {
        if let (Some(table), Some(class)) = (self.tables.get(&(start, end)), self.probe) {
            return self.picked(table, class);
        }
        let mut text = self.render(start, end, inner);
        if let Some(prefix) = self.at(start, end).find_map(|m| m.prefix.as_ref()) {
            text = format!("{prefix} {text}");
        }
        if let Some(class) = self.probe {
            text = self.probed(class, start, end, text);
        }
        let text = self
            .at(start, end)
            .fold(text, |text, m| self.switched(m, start, end, text));
        match self.pins.get(&(start, end)) {
            Some(pin) => self.pinned(*pin, start, end, &text),
            None => text,
        }
    }

    /// The body at `start..end`, written as `text` with its switches, next
    /// to a copy of the original on one line that gives its type.
    fn pinned(&self, pin: Pin, start: usize, end: usize, text: &str) -> String {
        let original = one_line(&self.blank[start..end]);
        let function = if pin.is_async { "async () =>" } else { "() =>" };
        if pin.block {
            format!(
                "{{return ({TYPED_SWITCH}() ? ({function} {text})() as never : ({function} {original})());}}"
            )
        } else {
            format!("({TYPED_SWITCH}() ? ({text}) as never : ({original}))")
        }
    }

    /// The field of `table` under another name with its own value, one value
    /// for each mutant, and a property in the field's place that picks one.
    /// Every mutant's value is on the line of the mutant.
    fn picked(&self, table: &tables::Table, class: &str) -> String {
        let source = self.source;
        let (declaration, of) = (&table.declaration, &table.of);
        let name = &source[table.name.clone()];
        let mut text = format!(
            "{}{name}__dgf{}",
            &source[declaration.start..table.name.start],
            &source[table.name.end..declaration.end]
        );
        let ids: Vec<&&Mutant> = self
            .mutants
            .iter()
            .filter(|m| declaration.contains(&m.site_start))
            .collect();
        let mut picks = String::new();
        for m in &ids {
            let (id, line) = (m.id, position(source.as_bytes(), m.site_start).0);
            let value = one_line(&format!(
                "{}{}{}{}",
                table.prefix,
                &self.blank[table.value.start..m.start_byte],
                m.replacement,
                &self.blank[m.end_byte..table.value.end]
            ));
            text.push_str(&format!(
                "\n#line {line}\nprivate static {class}.Held<{of}> {name}__{id}; private static {of} {name}__dgf{id}() \
                 {{ return ({name}__{id} ?? ({name}__{id} = new {class}.Held<{of}>({value}))).Value; }}"
            ));
            picks.push_str(&format!("case {id}: return {name}__dgf{id}(); "));
        }
        let first = ids.iter().map(|m| m.id).min().unwrap_or_default();
        let last = ids.iter().map(|m| m.id).max().unwrap_or_default();
        let line = position(source.as_bytes(), declaration.end).0;
        text.push_str(&format!(
            "\n#line {line}\nprivate static {of} {name} {{ get {{ switch ({class}.Among({first}, {last})) {{ {picks}default: return {name}__dgf; }} }} }}"
        ));
        text
    }

    /// The mutants whose switch goes around `start..end`.
    fn at(&self, start: usize, end: usize) -> impl Iterator<Item = &&Mutant> {
        self.mutants
            .iter()
            .filter(move |m| m.site_start == start && m.site_end == end)
    }

    fn switched(&self, m: &Mutant, start: usize, end: usize, text: String) -> String {
        let switch = (self.switch)(m.id);
        match m.condition {
            Some(Condition::False) => format!("(({text}) && !{switch})"),
            Some(Condition::True) => format!("(({text}) || {switch})"),
            Some(Condition::Negated) => format!("(({text}) != {switch})"),
            None => self.copied(m, start, end, &switch, &text),
        }
    }
}

/// `checked` in a run that records reach, else `text`. Text on several
/// lines is written once, or the lines below would get other numbers.
fn once(class: &str, checked: &str, text: &str) -> String {
    match text.contains('\n') {
        true => checked.to_string(),
        false => format!("({class}.Probing ? {checked} : ({text}))"),
    }
}

/// The original `text`, watched for an exception where one of `probed` leaves
/// out evaluating it: such a mutant changes that.
fn watched(class: &str, probed: &[&&Mutant], text: &str) -> String {
    let mut skipping = probed.iter().filter(|m| skips(m)).map(|m| m.id);
    let Some(first) = skipping.next() else {
        return format!("({text})");
    };
    let last = skipping.next_back().unwrap_or(first);
    format!("{class}.Exit({first}, {class}.Enter({first}, {last}) & ({text}))")
}

/// Whether the mutant leaves out evaluating the expression it replaces.
fn skips(m: &Mutant) -> bool {
    matches!(m.mutator, "condition" | "conditional")
}

/// A mutant whose value its site can work out next to the original's.
fn checkable(m: &Mutant) -> bool {
    m.probe && m.condition.is_none() && !m.statement && !m.multiline && m.prefix.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_emptied_typescript_function_body_keeps_its_inferred_return_type() {
        let src = "const rowOf = (a: number) => { return { a }; };
class K {
  n = 0;
  constructor(x: number) { this.n = x; }
  set v(n: number) { this.n = n; }
  get g() { return this.n; }
  f(a: number) { if (a > 1) { return 1; } return 2; }
}
";
        let found = mutate(src, Language::TypeScript, &Settings::default()).unwrap();
        let blocks: Vec<&Mutant> = found
            .mutants
            .iter()
            .filter(|m| m.mutator == "block")
            .collect();
        let refs: Vec<&Mutant> = found.mutants.iter().collect();
        let typed = schemata_typed(
            src,
            Language::TypeScript,
            &refs,
            &|id| format!("s{id}"),
            true,
        );
        let ends = |m: &Mutant| {
            typed.contains(&format!(
                "{{if (s{}) {{{{}};return undefined as never;}}",
                m.id
            ))
        };
        let by_original = |start: &str| {
            blocks
                .iter()
                .find(|m| m.original.starts_with(start))
                .unwrap_or_else(|| panic!("no block mutant at {start}: {blocks:?}"))
        };
        assert!(ends(by_original("{ return { a }")), "{typed}");
        assert!(ends(by_original("{ return this.n")), "{typed}");
        assert!(ends(by_original("{ if (a > 1)")), "{typed}");
        // Not the last statement, and functions that cannot return a value.
        assert!(!ends(by_original("{ return 1; }")), "{typed}");
        assert!(!ends(by_original("{ this.n = x")), "{typed}");
        assert!(!ends(by_original("{ this.n = n")), "{typed}");
        // JavaScript has no types to keep.
        let plain = schemata(src, Language::TypeScript, &refs, &|id| format!("s{id}"));
        assert!(!plain.contains("return undefined as never"));
    }

    #[test]
    fn a_statement_left_out_changes_no_type() {
        let src = "class A {\n  readonly page;\n  constructor(n: number) {\n    \
            this.page = of(n);\n  }\n}\n";
        let text = typed(src);
        assert!(text.contains("{if (s0) {{};__dgfEnd();} else {{"), "{text}");
        let found = mutate(src, Language::TypeScript, &Settings::default()).unwrap();
        let refs: Vec<&Mutant> = found.mutants.iter().collect();
        let plain = schemata(src, Language::TypeScript, &refs, &|id| format!("s{id}"));
        assert!(!plain.contains("__dgfEnd"), "{plain}");
    }

    /// The TypeScript file `src` with every mutant switched in as `s<id>`.
    fn typed(src: &str) -> String {
        let found = mutate(src, Language::TypeScript, &Settings::default()).unwrap();
        let refs: Vec<&Mutant> = found.mutants.iter().collect();
        let text = schemata_typed(
            src,
            Language::TypeScript,
            &refs,
            &|id| format!("s{id}"),
            true,
        );
        assert_eq!(text.lines().count(), src.lines().count(), "{text}");
        let tree = crate::parse(&text, Language::TypeScript, "test").unwrap();
        assert!(!tree.root_node().has_error(), "{text}");
        text
    }

    #[test]
    fn a_function_with_an_inferred_return_type_keeps_a_copy_of_its_body_for_the_type() {
        // A switch in the test of `?:` stops it narrowing `read`: the copy
        // on the other side is what the return type is taken from.
        let src = "class Page {
  plan = computed(() => {
    const read = this.reading();
    return read && read !== 'failed' ? read : null;
  });
  name = computed(() => this.first() ?? 'nobody');
}
";
        let text = typed(src);
        assert!(
            text.contains("plan = computed(() => {return (__dgfRuns() ? (() => {if (s0) {"),
            "{text}"
        );
        assert!(
            text.contains(
                "})() as never : (() => {     const read = this.reading();     return read && read !== 'failed' ? read : null;   })());}"
            ),
            "{text}"
        );
        // An arrow's expression needs no function around it.
        assert!(
            text.contains(") as never : (this.first() ?? 'nobody')))"),
            "{text}"
        );
        assert!(text.contains("(() => (__dgfRuns() ? ("), "{text}");
        // JavaScript has no types to keep.
        let found = mutate(src, Language::TypeScript, &Settings::default()).unwrap();
        let refs: Vec<&Mutant> = found.mutants.iter().collect();
        let plain = schemata(src, Language::TypeScript, &refs, &|id| format!("s{id}"));
        assert!(!plain.contains("__dgfRuns"), "{plain}");
    }

    #[test]
    fn only_the_outermost_function_keeps_a_copy_and_an_async_one_awaits_it() {
        let src = "export async function load(ids: string[]) {
  if (ids.length === 0) { return []; }
  const rows = await Promise.all(ids.map((id) => fetchRow(id + '!')));
  return rows.filter((row) => row.on && row.kind === 'a');
}
";
        let text = typed(src);
        assert_eq!(text.matches("__dgfRuns()").count(), 1, "{text}");
        assert!(
            text.contains("{return (__dgfRuns() ? (async () => {"),
            "{text}"
        );
        assert!(text.contains("})() as never : (async () => {"), "{text}");
    }

    #[test]
    fn functions_whose_type_cannot_change_or_must_stay_as_written_keep_no_copy() {
        for (why, src) in [
            ("it says its type", "function f(a: number): number { if (a > 1) { return 1; } return a + 2; }\n"),
            ("it returns nothing", "function f(a: number) { if (a > 1) { save(a + 1); } }\n"),
            ("a constructor", "class C { constructor(a: number) { this.a = a > 1 ? a : 0; } }\n"),
            ("a setter", "class C { set v(a: number) { this.a = a > 1 ? a : 0; } }\n"),
            ("a generator", "function* f(a: number) { if (a > 1) { yield a + 1; } return a + 2; }\n"),
            ("a generator method", "class C { *f(a: number) { if (a > 1) { yield a + 1; } return a + 2; } }\n"),
            ("its return may be a type predicate", "const isBig = (a: number | null) => a !== null && a > 1;\n"),
            ("its return may be a type predicate", "function isBig(a: number | null) { return a !== null && a > 1; }\n"),
            ("a tagged template spanning lines", "function f(a: number) { if (a > 1) { return 1; } return String.raw`a\nb`.length + a; }\n"),
        ] {
            assert!(!typed(src).contains("__dgfRuns"), "{why}: {}", typed(src));
        }
        // With a parameter, a return that cannot narrow it is no predicate.
        for src in [
            "const pick = (a: string | null) => a && a !== 'x' ? a : null;\n",
            "function pick(a: string | null) { return a && a !== 'x' ? a : null; }\n",
            "function pick(a: number) { if (a > 1) { return 'big'; } return a > 0 ? 'small' : null; }\n",
            "class C { get big() { return this.a > 1 && this.b; } }\n",
        ] {
            assert!(typed(src).contains("__dgfRuns() ?"), "{}", typed(src));
        }
    }

    #[test]
    fn a_chained_nullish_mutant_is_parenthesized_in_the_switched_code() {
        let src = "const pick = (a?: string, b?: string) => a ?? b ?? '';
";
        let found = mutate(src, Language::TypeScript, &Settings::default()).unwrap();
        let logical: Vec<&Mutant> = found
            .mutants
            .iter()
            .filter(|m| m.mutator == "logical")
            .collect();
        let switched = schemata(src, Language::TypeScript, &logical, &|id| format!("on{id}"));
        assert!(switched.contains("? ((a ?? b) && '')"), "{switched}");
        assert!(switched.contains("? (a && b)"), "{switched}");
        // `??` next to `&&` or `||` without parentheses does not parse.
        assert!(!switched.contains("?? b && ''"), "{switched}");
    }

    #[test]
    fn a_typescript_switch_keeps_the_type_of_the_original() {
        let src = "const make = (a: number) => a + 1;\n";
        let found = mutate(src, Language::TypeScript, &Settings::default()).unwrap();
        let arrow = found
            .mutants
            .iter()
            .find(|m| m.mutator == "arrow")
            .expect("an arrow mutant");
        let typed = schemata_typed(src, Language::TypeScript, &[arrow], &|_| "on".into(), true);
        assert!(
            typed.contains("(on ? ((a: number) => undefined) as never : ((a: number) => a + 1))"),
            "{typed}"
        );
        // JavaScript has no `as`.
        let plain = schemata(src, Language::TypeScript, &[arrow], &|_| "on".into());
        assert!(
            plain.contains("(on ? ((a: number) => undefined) : ((a: number) => a + 1))"),
            "{plain}"
        );
    }

    #[test]
    fn comparisons_without_side_effects_and_conditions_are_probed() {
        let src = "class C {\n    int M(int a, int[] xs, System.Func<int, bool> f) {\n        if (a > xs.Length) { return 1; }\n        if (Count() >= a) { return 2; }\n        f = x => x < a;\n        return 0;\n    }\n    int Count() => 3;\n}\n";
        let found = mutate(src, Language::CSharp, &Settings::default()).unwrap();
        let probed = |mutator: &str, original: &str, line: usize| {
            found
                .mutants
                .iter()
                .filter(|m| m.mutator == mutator && m.original == original && m.line == line)
                .map(|m| m.probe)
                .collect::<Vec<_>>()
        };
        // `a > xs.Length`: names and member access only.
        assert_eq!(probed("relational", ">", 3), [true, true]);
        // A call would run again.
        assert_eq!(probed("relational", ">=", 4), [false, false]);
        // A lambda may be an expression tree.
        assert_eq!(probed("relational", "<", 5), [false, false]);
        // An `if` that becomes `false` leaves out a call that may do more
        // than read.
        assert_eq!(probed("condition", "Count() >= a", 4), [false]);
        assert_eq!(probed("condition", "a > xs.Length", 3), [true]);

        let chosen: Vec<&Mutant> = found.mutants.iter().filter(|m| m.line == 3).collect();
        let switched = schemata_probed(src, &chosen, &|id| format!("S({id})"), "P");
        // The `if` and its comparison share the site: one call checks the
        // condition mutant and both comparisons, and the original is
        // evaluated in one arm only. Negation always changes the value.
        assert!(
            switched.contains("(P.Probing ? P.Check(P.Exit(0, P.Enter(0, 0) & (a > xs.Length)), 0, (false), 2, (a < xs.Length), 3, (a >= xs.Length)) : (a > xs.Length))"),
            "{switched}"
        );
        // Without a probe class, nothing changes.
        assert!(
            !schemata(src, Language::CSharp, &chosen, &|id| format!("S({id})")).contains("Probing")
        );
    }

    /// The body `line` of a C# method with every mutant switched in, and the
    /// mutators probed there.
    fn probed_line(line: &str) -> (String, Vec<&'static str>) {
        let src = format!("class C {{\n    object M(int a, bool on, bool off, string s, C c, int? n) {{\n        {line}\n        return null;\n    }}\n}}\n");
        let found = mutate(&src, Language::CSharp, &Settings::default()).unwrap();
        let chosen: Vec<&Mutant> = found.mutants.iter().filter(|m| !m.statement).collect();
        let text = schemata_probed(&src, &chosen, &|id| format!("S({id})"), "P");
        let tree = crate::parse(&text, Language::CSharp, "test").unwrap();
        assert!(!tree.root_node().has_error(), "{text}");
        let probed = chosen.iter().filter(|m| m.probe).map(|m| m.mutator);
        (text.clone(), probed.collect())
    }

    #[test]
    fn a_condition_is_probed_only_where_it_just_reads() {
        for (line, probed) in [
            ("if (string.IsNullOrEmpty(s)) { a = 1; }", true),
            ("if (c.Items.Any(x => x.Id == a)) { a = 1; }", true),
            (
                "if (c is null || c.Name is \"x\" or \"y\") { a = 1; }",
                true,
            ),
            ("if (c.Prices[s] == a) { a = 1; }", true),
            ("if (!c.Seen.Add(a)) { a = 1; }", false),
            ("if (int.Parse(s) == a) { a = 1; }", false),
            ("if (Any()) { a = 1; }", false),
            ("if (a++ == 1) { a = 1; }", false),
            ("if (c.Items.Any(x => c.Seen.Add(x))) { a = 1; }", false),
        ] {
            assert_eq!(probed_line(line).1.contains(&"condition"), probed, "{line}");
        }
    }

    #[test]
    fn the_condition_of_a_choice_is_probed_where_it_is() {
        let (text, probed) = probed_line("return s.Contains(\"b\") ? a : 2;");
        assert_eq!(probed, ["conditional", "conditional"]);
        assert!(
            text.contains(": ((P.Probing ? P.Check(P.Exit(0, P.Enter(0, 1) & (s.Contains("),
            "{text}"
        );
        assert!(text.contains(", 0, (true), 1, (false))"), "{text}");
        assert!(probed_line("return Make() ? a : 2;").1.is_empty());
    }

    #[test]
    fn a_null_check_is_probed_on_its_left_side() {
        let (text, probed) = probed_line("return Find(s) ?? c.Name;");
        assert_eq!(probed, ["nullcoalescing"]);
        assert!(
            text.contains("(P.Probing ? P.Filled((Find(s)), 2) : (Find(s))) ?? c.Name"),
            "{text}"
        );
    }

    #[test]
    fn and_and_or_are_probed_where_the_right_side_cannot_throw() {
        let logical = |line| probed_line(line).1.contains(&"logical");
        assert!(logical("return on && !off;"));
        assert!(logical("return on || a > 3;"));
        assert!(!logical("return s != null && s.Length > 3;"));
        assert!(!logical("return HasValue && Value;"));
        assert!(!logical("return on && 6 / a == 2;"));
        assert!(!logical("return Ready() && on;"));
    }

    #[test]
    fn a_probed_expression_on_several_lines_is_written_once() {
        let src = "class C {\n    int M(int a, int b) {\n        if (a >\n            b) { return 1; }\n        return 0;\n    }\n}\n";
        let found = mutate(src, Language::CSharp, &Settings::default()).unwrap();
        let chosen: Vec<&Mutant> = found
            .mutants
            .iter()
            .filter(|m| m.line == 3 && !m.multiline)
            .collect();
        assert!(chosen.iter().any(|m| m.probe));
        let text = schemata_probed(src, &chosen, &|id| format!("S({id})"), "P");
        assert_eq!(text.lines().count(), src.lines().count(), "{text}");
        assert!(text.contains(", 0, P.Probing && (false)"), "{text}");
    }

    #[test]
    fn levels_parse() {
        assert_eq!("Basic".parse::<Level>(), Ok(Level::Basic));
        assert_eq!("advanced".parse::<Level>(), Ok(Level::Advanced));
        assert!("complete".parse::<Level>().is_err());
        assert!("full".parse::<Level>().is_err());
        assert!(Level::Basic < Level::Standard);
    }

    #[test]
    fn names_match_in_any_case() {
        assert!(names("relational", "relational"));
        assert!(names("Relational", "relational"));
        assert!(!names("Equality", "relational"));
        assert!(names("all", "block"));
        assert!(!names("logical", "relational"));
        assert!(is_known("Statement") && !is_known("EqualityOperator"));
        assert!(MUTATORS.iter().all(|m| mutator(m.name).is_some()));
    }

    #[test]
    fn method_filter_matches_name_parts() {
        let filter =
            MethodFilter::new(&["*Log*".into(), "ToString".into(), "Console.Write".into()])
                .unwrap();
        assert!(filter.matches("_logger.LogInformation"));
        assert!(filter.matches("Login"));
        assert!(filter.matches("x.ToString"));
        assert!(filter.matches("ToString<int>"));
        assert!(filter.matches("System.Console.Write"));
        assert!(!filter.matches("Catalog.Get"));
        assert!(!filter.matches("x.ToStringy"));
        assert!(!filter.matches("Console.WriteLine"));
    }

    #[test]
    fn position_is_one_based() {
        assert_eq!(position(b"ab\ncd", 4), (2, 2));
        assert_eq!(position(b"ab", 0), (1, 1));
    }

    #[test]
    fn one_line_copies_keep_javascript_statements_apart() {
        let src = "function f(a: number) {
  switch (a) {
    case 1:
      save(a)
      return 1
    case 2:
      return 2
  }
  return 0
}
";
        let mutants = mutants(src, Language::TypeScript).unwrap();
        let emptied = mutants
            .iter()
            .find(|m| m.original == "return 2" && m.replacement == ";")
            .unwrap();
        let text = schemata(src, Language::TypeScript, &[emptied], &|id| {
            format!("on({id})")
        });
        assert!(
            text.contains("save(a);      return 1;    case 2:"),
            "{text}"
        );
        let tree = crate::parse(&text, Language::TypeScript, "test").unwrap();
        assert!(!tree.root_node().has_error(), "{text}");
    }

    #[test]
    fn multi_line_copies_keep_strings_and_line_numbers() {
        let src = "class C { bool M(string s) {\n  return s == @\"a\nb\";\n} }";
        let mutants = mutants(src, Language::CSharp).unwrap();
        let equality = mutants.iter().find(|m| m.replacement == "!=").unwrap();
        assert!(equality.multiline);
        let text = schemata(src, Language::CSharp, &[equality], &|id| format!("S({id})"));
        assert_eq!(
            text,
            "class C { bool M(string s) {\n  return (S(0) ? (\n#line 2\ns != @\"a\nb\"\n#line 2\n) : (s == @\"a\nb\"));\n} }"
        );

        let src = "function f(s: string, y: number) {\n  return s === `a\r\n${y}` && y > 0;\n}\n";
        let found = super::mutants(src, Language::TypeScript).unwrap();
        let logical = found.iter().find(|m| m.mutator == "logical").unwrap();
        assert!(logical.multiline);
        let text = schemata(src, Language::TypeScript, &[logical], &|_| "on".into());
        assert!(text.contains("(on ? (s === `a\\n${y}` || y > 0)"), "{text}");
        assert_eq!(text.lines().count(), src.lines().count());
    }

    #[test]
    fn statement_switches_and_comment_free_copies() {
        let src = "class C { void M(int a) {\n  Save(a); // keep\n  a++;\n} }";
        let mutants = mutants(src, Language::CSharp).unwrap();
        let save = mutants.iter().find(|m| m.original == "Save(a);").unwrap();
        assert!(save.statement);
        let text = schemata(src, Language::CSharp, &[save], &|id| format!("S({id})"));
        assert_eq!(text.lines().count(), src.lines().count());
        assert!(
            text.contains("{if (S(0)) {;} else {Save(a);}} // keep"),
            "{text}"
        );
    }
}
