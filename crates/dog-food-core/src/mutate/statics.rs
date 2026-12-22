//! C# code that works with state a test process keeps from one test to the
//! next: static fields and properties that change after they were set up.

use std::collections::BTreeSet;
use std::ops::Range;

use tree_sitter::Node;

use super::{text, walk};
use crate::{Error, Language};

/// Members that hold code which runs after the type was set up.
const MEMBERS: &[&str] = &[
    "method_declaration",
    "constructor_declaration",
    "destructor_declaration",
    "property_declaration",
    "indexer_declaration",
    "event_declaration",
    "operator_declaration",
    "conversion_operator_declaration",
];

/// What the methods that change a collection or a cache start with.
const CHANGERS: &[&str] = &[
    "Add",
    "Append",
    "Clear",
    "Dequeue",
    "Enqueue",
    "ExceptWith",
    "GetOrAdd",
    "GetOrCreate",
    "Insert",
    "IntersectWith",
    "Pop",
    "Push",
    "Remove",
    "Set",
    "TryAdd",
    "TryDequeue",
    "TryPop",
    "TryRemove",
    "TryTake",
    "TryUpdate",
    "UnionWith",
];

/// The byte ranges of the members in the C# file `source` that use a static
/// field or property of the file which one of its members changes: a value
/// cached on first use, a counter, a registry. What such a member does can
/// depend on the tests that ran before in the same process. A static that
/// only its initializer or a static constructor sets does not count.
pub fn members_with_changing_statics(source: &str) -> Result<Vec<Range<usize>>, Error> {
    crate::guarded("<memory>", || {
        let tree = crate::parse(source, Language::CSharp, "<memory>")?;
        Ok(members_in(tree.root_node(), source.as_bytes()))
    })
}

/// A member that fills a static on first use: what it runs to do so runs once
/// per process, in whichever test asks first, for every test after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fill {
    /// The type the member is in, by its own name.
    pub owner: String,
    /// The member's names in a stack trace (a property has two).
    pub names: Vec<String>,
    /// Where the member is, in bytes.
    pub member: Range<usize>,
    /// The parts of it that run only while the static is not filled.
    pub parts: Vec<Range<usize>>,
}

/// The members in the C# file `source` that fill a static field or property of
/// the file on first use: `??=`, or a change behind a check of its value.
pub fn static_fills(source: &str) -> Result<Vec<Fill>, Error> {
    crate::guarded("<memory>", || {
        let tree = crate::parse(source, Language::CSharp, "<memory>")?;
        let src = source.as_bytes();
        let (statics, members) = statics_and_members(tree.root_node(), src);
        Ok(members
            .into_iter()
            .filter_map(|member| fill_in(member, &statics, src))
            .collect())
    })
}

fn fill_in(member: Node, statics: &BTreeSet<String>, src: &[u8]) -> Option<Fill> {
    let mut parts = Vec::new();
    walk(member, &mut |node| {
        parts.extend(filled_by(node, statics, src));
    });
    if parts.is_empty() {
        return None;
    }
    let owner = std::iter::successors(member.parent(), Node::parent)
        .find_map(|n| n.child_by_field_name("name"))?;
    Some(Fill {
        owner: text(owner, src).to_string(),
        names: names_in_a_stack(member, src),
        member: member.byte_range(),
        parts,
    })
}

fn names_in_a_stack(member: Node, src: &[u8]) -> Vec<String> {
    let name = member.child_by_field_name("name").map(|n| text(n, src));
    match (member.kind(), name) {
        ("property_declaration", Some(name)) => vec![format!("get_{name}"), format!("set_{name}")],
        ("indexer_declaration", _) => vec!["get_Item".into(), "set_Item".into()],
        ("constructor_declaration", _) => vec![".ctor".into()],
        (_, Some(name)) => vec![name.to_string()],
        _ => Vec::new(),
    }
}

/// The part of `node` that runs only while one of `statics` is not filled.
fn filled_by(node: Node, statics: &BTreeSet<String>, src: &[u8]) -> Option<Range<usize>> {
    match node.kind() {
        "assignment_expression" => {
            let filled = used(node.child_by_field_name("left")?, statics, src);
            let right = node.child_by_field_name("right")?;
            let part = if has_token(node, &["??="]) {
                right
            } else {
                after_coalescing(right, &filled, src)?
            };
            (!filled.is_empty()).then(|| part.byte_range())
        }
        "binary_expression" => {
            let checked = used(node.child_by_field_name("left")?, statics, src);
            let part = after_coalescing(node, &checked, src)?;
            changes(part, &checked, src).then(|| part.byte_range())
        }
        "if_statement" | "conditional_expression" => {
            let checked = used(node.child_by_field_name("condition")?, statics, src);
            let branch = ["consequence", "alternative"]
                .into_iter()
                .filter_map(|branch| node.child_by_field_name(branch))
                .find(|branch| changes(*branch, &checked, src));
            match branch {
                Some(branch) => Some(branch.byte_range()),
                None => after_leaving(node, &checked, src),
            }
        }
        _ => None,
    }
}

/// `b` of `a ?? b` when `a` uses one of `names`.
fn after_coalescing<'t>(node: Node<'t>, names: &BTreeSet<String>, src: &[u8]) -> Option<Node<'t>> {
    let left = node.child_by_field_name("left")?;
    (node.kind() == "binary_expression"
        && has_token(node, &["??"])
        && !used(left, names, src).is_empty())
    .then(|| node.child_by_field_name("right"))?
}

/// What follows `check`, an `if` that leaves when one of `names` is filled,
/// when it changes one of them.
fn after_leaving(check: Node, names: &BTreeSet<String>, src: &[u8]) -> Option<Range<usize>> {
    let mut leaves = false;
    walk(check.child_by_field_name("consequence")?, &mut |n| {
        leaves |= n.kind() == "return_statement";
    });
    let rest: Vec<Node> =
        std::iter::successors(check.next_named_sibling(), Node::next_named_sibling).collect();
    let fills = leaves && rest.iter().any(|n| changes(*n, names, src));
    fills.then(|| rest[0].start_byte()..rest[rest.len() - 1].end_byte())
}

/// Whether `node` changes one of `names`.
fn changes(node: Node, names: &BTreeSet<String>, src: &[u8]) -> bool {
    let mut found = false;
    walk(node, &mut |n| {
        found |= changed_by(n, src).is_some_and(|target| !used(target, names, src).is_empty());
    });
    found
}

/// The names of the file's static fields and properties, and its members that
/// run after their type was set up.
fn statics_and_members<'t>(root: Node<'t>, src: &[u8]) -> (BTreeSet<String>, Vec<Node<'t>>) {
    let mut statics = BTreeSet::new();
    let mut members = Vec::new();
    walk(root, &mut |node| {
        let fixed = is_static(node, src);
        if fixed {
            statics.extend(declared(node, src));
        }
        // A static constructor sets its type up.
        if MEMBERS.contains(&node.kind()) && !(fixed && node.kind() == "constructor_declaration") {
            members.push(node);
        }
    });
    (statics, members)
}

fn members_in(root: Node, src: &[u8]) -> Vec<Range<usize>> {
    let (statics, members) = statics_and_members(root, src);
    let mut changed = BTreeSet::new();
    for member in &members {
        walk(*member, &mut |node| {
            if let Some(target) = changed_by(node, src) {
                changed.extend(used(target, &statics, src));
            }
        });
    }
    members
        .iter()
        .filter(|member| !used(**member, &changed, src).is_empty())
        .map(Node::byte_range)
        .collect()
}

pub(super) fn is_static(node: Node, src: &[u8]) -> bool {
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .any(|child| child.kind() == "modifier" && text(child, src) == "static");
    found
}

/// The names a static field or property declaration gives.
fn declared(node: Node, src: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut name_of = |node: Node| {
        let name = node.child_by_field_name("name");
        names.extend(name.map(|n| text(n, src).to_string()));
    };
    match node.kind() {
        "property_declaration" => name_of(node),
        "field_declaration" => walk(node, &mut |n| {
            if n.kind() == "variable_declarator" {
                name_of(n);
            }
        }),
        _ => {}
    }
    names
}

/// The expression whose value `node` changes: what it assigns, counts up or
/// down, passes by reference, or calls a method on that changes it.
pub(super) fn changed_by<'t>(node: Node<'t>, src: &[u8]) -> Option<Node<'t>> {
    match node.kind() {
        "assignment_expression" => node.child_by_field_name("left"),
        "prefix_unary_expression" | "postfix_unary_expression" => {
            has_token(node, &["++", "--"]).then_some(node)
        }
        "argument" => has_token(node, &["ref", "out"]).then_some(node),
        "invocation_expression" => changed_by_call(node, src),
        _ => None,
    }
}

pub(super) fn has_token(node: Node, tokens: &[&str]) -> bool {
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .any(|child| tokens.contains(&child.kind()));
    found
}

fn changed_by_call<'t>(call: Node<'t>, src: &[u8]) -> Option<Node<'t>> {
    let function = call.child_by_field_name("function")?;
    let method = text(function.child_by_field_name("name")?, src);
    CHANGERS
        .iter()
        .any(|start| method.starts_with(start))
        .then(|| function.child_by_field_name("expression"))?
}

/// Which of `names` appear in `node`.
pub(super) fn used(node: Node, names: &BTreeSet<String>, src: &[u8]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    walk(node, &mut |n| {
        if n.kind() == "identifier" {
            found.extend(names.get(text(n, src)).cloned());
        }
    });
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names of the members found in a class with `body`.
    fn found(body: &str) -> Vec<String> {
        let source = format!("class C\n{{\n{body}\n}}\n");
        members_with_changing_statics(&source)
            .unwrap()
            .into_iter()
            .map(|range| {
                let head = source[range].split(['(', '{', '=']).next().unwrap();
                head.split_whitespace().last().unwrap().to_string()
            })
            .collect()
    }

    #[test]
    fn a_value_cached_on_first_use_marks_every_member_that_uses_it() {
        let body = "private static int doubled = -1;
            public static int Doubled(int x) { if (doubled < 0) { doubled = x * 2; } return doubled; }
            public static bool Known() => doubled >= 0;
            public static int Scaled(int x) => Doubled(x) + 1;";
        assert_eq!(found(body), ["Doubled", "Known"]);
        assert_eq!(
            found("static string name; static string Name => name ??= Read();"),
            ["Name"]
        );
        assert_eq!(
            found("static C Current { get; set; } void Use() { C.Current = this; }"),
            ["Current", "Use"]
        );
    }

    /// Each member that fills a static, with the parts that run once.
    fn fills(body: &str) -> Vec<(String, Vec<String>)> {
        let source = format!("class C\n{{\n{body}\n}}\n");
        let found = static_fills(&source).unwrap();
        assert!(found.iter().all(|fill| fill.owner == "C"));
        let part = |range: Range<usize>| source[range].to_string();
        found
            .into_iter()
            .map(|f| (f.names[0].clone(), f.parts.into_iter().map(part).collect()))
            .collect()
    }

    #[test]
    fn a_static_filled_on_first_use_is_found_with_the_part_that_runs_once() {
        for (body, name, part) in [
            ("static C a; static C Get() => a ??= Build();", "Get", "Build()"),
            ("static C a; static C Get => a ??= Build();", "get_Get", "Build()"),
            ("static C a; static C Get() => a ?? (a = Build());", "Get", "(a = Build())"),
            ("static C a; static C Get() => a = a ?? Build();", "Get", "Build()"),
            ("static C a; static C Get() => a == null ? (a = Build()) : a;", "Get", "(a = Build())"),
            ("static C a; C() { if (a == null) { a = Build(); } }", ".ctor", "{ a = Build(); }"),
            (
                "static C a; static C Get() { if (a != null) return a; a = Build(); return a; }",
                "Get",
                "a = Build(); return a;",
            ),
            (
                "static Dictionary<int, C> all = new(); static C Get(int k) { if (!all.TryGetValue(k, out var c)) { c = Build(k); all[k] = c; } return c; }",
                "Get",
                "{ c = Build(k); all[k] = c; }",
            ),
        ] {
            let expected = vec![(name.to_string(), vec![part.to_string()])];
            assert_eq!(fills(body), expected, "{body}");
        }
    }

    #[test]
    fn a_change_that_happens_every_time_fills_nothing() {
        for body in [
            "static int n; int Next() => ++n;",
            "static C a; void Use() { a = this; }",
            "C a; C Get() => a ??= Build();",
            "static C a = Build(); static bool Has() => a != null;",
            "static int n; int b; void Go() { if (b > 1) { return; } n = 2; }",
        ] {
            assert!(fills(body).is_empty(), "{body}");
        }
    }

    #[test]
    fn counters_references_and_collections_change_too() {
        assert_eq!(found("static int n; int Next() { return ++n; }"), ["Next"]);
        assert_eq!(
            found("static int n; int Next() => Interlocked.Increment(ref n);"),
            ["Next"]
        );
        let cache = "static readonly ConcurrentDictionary<int, string> cache = new();";
        assert_eq!(
            found(&format!(
                "{cache} string Get(int k) => cache.GetOrAdd(k, Make);"
            )),
            ["Get"]
        );
        assert_eq!(
            found(&format!("{cache} void Put(int k) {{ cache[k] = null; }}")),
            ["Put"]
        );
    }

    #[test]
    fn statics_that_stay_as_they_were_set_up_do_not_count() {
        assert!(found(
            "static readonly int[] Steps = { 1, 2 };
            static readonly int limit;
            static C() { limit = 3; }
            int count;
            bool Over(int x) { count = x; return x > limit && Steps.Contains(x); }"
        )
        .is_empty());
        assert!(found("const int Max = 3; int Cap(int x) => x > Max ? Max : x;").is_empty());
    }
}
