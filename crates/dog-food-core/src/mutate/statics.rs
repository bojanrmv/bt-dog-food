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

fn members_in(root: Node, src: &[u8]) -> Vec<Range<usize>> {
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

fn is_static(node: Node, src: &[u8]) -> bool {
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
fn changed_by<'t>(node: Node<'t>, src: &[u8]) -> Option<Node<'t>> {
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

fn has_token(node: Node, tokens: &[&str]) -> bool {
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
fn used(node: Node, names: &BTreeSet<String>, src: &[u8]) -> BTreeSet<String> {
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
