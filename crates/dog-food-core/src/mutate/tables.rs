//! C# tables of constants: private static readonly fields whose initial value
//! can be worked out again at any time. Each of their mutants gets a value of
//! its own, picked when the field is read, so that it needs no new process.

use std::collections::BTreeSet;
use std::ops::Range;

use tree_sitter::Node;

use super::statics::{changed_by, has_token, is_static, used};
use super::{text, walk};

/// A field whose value the sandbox picks on every read.
pub(super) struct Table {
    /// The declaration, up to its `;`.
    pub declaration: Range<usize>,
    pub name: Range<usize>,
    pub value: Range<usize>,
    /// The declared type, as written.
    pub of: String,
    /// What a bare `{ 1, 2 }` needs in front of it: `new int[] `.
    pub prefix: String,
}

/// The tables in a C# file that nothing in it changes or takes by reference.
pub(super) fn tables(root: Node, src: &[u8]) -> Vec<Table> {
    let mut found = Vec::new();
    walk(root, &mut |node| {
        if node.kind() == "field_declaration" {
            found.extend(table(node, src));
        }
    });
    if found.is_empty() {
        return found;
    }
    let names = found.iter().map(|t| name_of(t, src)).collect();
    let mut touched = BTreeSet::new();
    walk(root, &mut |node| {
        if let Some(target) = changed_by(node, src).or_else(|| referenced(node)) {
            touched.extend(used(target, &names, src));
        }
    });
    found.retain(|t| !touched.contains(&name_of(t, src)));
    found
}

fn name_of(table: &Table, src: &[u8]) -> String {
    String::from_utf8_lossy(&src[table.name.clone()]).into_owned()
}

/// What `node` takes by reference, which a property cannot give.
fn referenced(node: Node) -> Option<Node> {
    let by_reference = match node.kind() {
        "argument" => has_token(node, &["in", "ref", "out"]),
        "prefix_unary_expression" => has_token(node, &["&"]),
        "ref_expression" => true,
        _ => false,
    };
    by_reference.then_some(node)
}

fn table(field: Node, src: &[u8]) -> Option<Table> {
    let declaration = only_declaration(field, src)?;
    let of = declaration.child_by_field_name("type")?;
    let declarator = declaration.named_child(1)?;
    let single = declaration.named_child_count() == 2 && declarator.named_child_count() == 2;
    let (name, value) = (declarator.named_child(0)?, declarator.named_child(1)?);
    let fits = single && in_whole_type(field, src) && same_every_time(value, of, src);
    fits.then(|| Table {
        declaration: field.byte_range(),
        name: name.byte_range(),
        value: value.byte_range(),
        of: text(of, src).to_string(),
        prefix: prefix(value, of, src),
    })
}

/// The variables of a private static readonly field without attributes or
/// other modifiers.
fn only_declaration<'t>(field: Node<'t>, src: &[u8]) -> Option<Node<'t>> {
    let mut cursor = field.walk();
    let parts: Vec<Node> = field.named_children(&mut cursor).collect();
    let (declaration, modifiers) = parts.split_last()?;
    let plain = modifiers.iter().all(|m| {
        m.kind() == "modifier" && matches!(text(*m, src), "private" | "static" | "readonly")
    });
    let readonly = modifiers.iter().any(|m| text(*m, src) == "readonly");
    let fits = declaration.kind() == "variable_declaration"
        && plain
        && readonly
        && is_static(field, src)
        && !field.has_error()
        && text(field, src).ends_with(';');
    fits.then_some(*declaration)
}

/// Whether all of the type around `field` is in this file.
fn in_whole_type(field: Node, src: &[u8]) -> bool {
    let Some(owner) = field.parent().and_then(|list| list.parent()) else {
        return false;
    };
    let mut cursor = owner.walk();
    let partial = owner
        .children(&mut cursor)
        .any(|child| child.kind() == "modifier" && text(child, src) == "partial");
    !partial
        && matches!(
            owner.kind(),
            "class_declaration" | "struct_declaration" | "record_declaration"
        )
}

fn prefix(value: Node, of: Node, src: &[u8]) -> String {
    if value.kind() != "initializer_expression" {
        return String::new();
    }
    let array = match of.kind() {
        "nullable_type" => of.named_child(0).unwrap_or(of),
        _ => of,
    };
    format!("new {} ", text(array, src))
}

/// Types whose constructors only build a value.
const VALUES: &[&str] = &[
    "DateOnly",
    "DateTime",
    "DateTimeOffset",
    "Dictionary",
    "Guid",
    "HashSet",
    "KeyValuePair",
    "List",
    "Queue",
    "Regex",
    "SortedDictionary",
    "SortedList",
    "SortedSet",
    "Stack",
    "TimeOnly",
    "TimeSpan",
    "Uri",
    "Version",
];

/// Properties that give another value each time.
const CLOCKS: &[&str] = &["Now", "TickCount", "TickCount64", "Today", "UtcNow"];

/// Whether `node`, of the type `of` where it does not say itself, gives the
/// same value whenever it is worked out, and does nothing else.
fn same_every_time(node: Node, of: Node, src: &[u8]) -> bool {
    let builds = match node.kind() {
        "implicit_object_creation_expression" => builds_a_value(of, src),
        "object_creation_expression" => named(node, "type", |t| builds_a_value(t, src)),
        _ => pure(node, src),
    };
    let mut cursor = node.walk();
    let parts: Vec<Node> = node.named_children(&mut cursor).collect();
    // `new()` inside a table has a type that only the compiler knows.
    builds
        && parts.into_iter().all(|part| {
            part.kind() != "implicit_object_creation_expression" && same_every_time(part, of, src)
        })
}

/// Whether `node` itself, whatever its parts, does nothing but give a value.
fn pure(node: Node, src: &[u8]) -> bool {
    match node.kind() {
        "invocation_expression" => named(node, "function", |f| pure_function(text(f, src))),
        "member_access_expression" => named(node, "name", |n| !CLOCKS.contains(&text(n, src))),
        "assignment_expression" => {
            named(node, "left", |l| l.kind() == "element_binding_expression")
        }
        "prefix_unary_expression" => !has_token(node, &["++", "--", "&", "*"]),
        kind => CONSTANT.contains(&kind),
    }
}

fn named(node: Node, field: &str, fits: impl Fn(Node) -> bool) -> bool {
    node.child_by_field_name(field).is_some_and(fits)
}

fn builds_a_value(of: Node, src: &[u8]) -> bool {
    let written = text(of, src);
    let name = written.split('<').next().unwrap_or(written);
    VALUES.contains(
        &name
            .rsplit('.')
            .next()
            .unwrap_or(name)
            .trim_end_matches('?'),
    )
}

/// `nameof(...)` and `TimeSpan.From...(...)`.
fn pure_function(name: &str) -> bool {
    name == "nameof" || name.starts_with("TimeSpan.From")
}

const CONSTANT: &[&str] = &[
    "argument",
    "argument_list",
    "array_creation_expression",
    "array_rank_specifier",
    "array_type",
    "binary_expression",
    "boolean_literal",
    "bracketed_argument_list",
    "cast_expression",
    "character_literal",
    "character_literal_content",
    "collection_element",
    "collection_expression",
    "comment",
    "conditional_expression",
    "default_expression",
    "element_binding_expression",
    "escape_sequence",
    "expression_element",
    "generic_name",
    "identifier",
    "implicit_array_creation_expression",
    "initializer_expression",
    "integer_literal",
    "null_literal",
    "nullable_type",
    "parenthesized_expression",
    "predefined_type",
    "qualified_name",
    "raw_string_literal",
    "real_literal",
    "string_literal",
    "string_literal_content",
    "tuple_element",
    "tuple_expression",
    "tuple_type",
    "type_argument_list",
    "typeof_expression",
    "verbatim_string_literal",
];

#[cfg(test)]
mod tests {
    use super::super::{mutate, schemata_probed, Mutant, Settings};
    use super::*;
    use crate::Language;

    /// The names of the tables in a class with `body`.
    fn names(body: &str) -> Vec<String> {
        let source = format!("class C\n{{\n{body}\n}}\n");
        let tree = crate::parse(&source, Language::CSharp, "test").unwrap();
        tables(tree.root_node(), source.as_bytes())
            .iter()
            .map(|t| name_of(t, source.as_bytes()))
            .collect()
    }

    fn switched(source: &str) -> String {
        let found = mutate(source, Language::CSharp, &Settings::default()).unwrap();
        let refs: Vec<&Mutant> = found.mutants.iter().collect();
        schemata_probed(source, &refs, &|id| format!("D.Is({id})"), "D")
    }

    #[test]
    fn constants_and_collections_of_them_are_tables() {
        for field in [
            "private static readonly int[] A = { 2 + 1, -1 };",
            "static readonly string[] A = [\"x\", nameof(C)];",
            "static readonly Dictionary<string, int[]> A = new() { [\"a\"] = new[] { 1 }, { \"b\", null } };",
            "static readonly System.Collections.Generic.HashSet<string> A = new System.Collections.Generic.HashSet<string>(StringComparer.Ordinal) { \"a\" };",
            "static readonly (int, string)[] A = new[] { (1, \"a\") };",
            "static readonly TimeSpan? A = TimeSpan.FromSeconds(5 * 60);",
        ] {
            assert_eq!(names(field), ["A"], "{field}");
        }
    }

    #[test]
    fn a_field_that_others_can_change_or_that_does_more_is_no_table() {
        for body in [
            "public static readonly int[] A = { 1 };",
            "static int[] A = { 1 };",
            "readonly int[] A = { 1 };",
            "[Old] static readonly int[] A = { 1 };",
            "static readonly int A = 1, B = 2;",
            "static readonly int[] A = Build();",
            "static readonly Shop A = new Shop(1);",
            "static readonly List<Shop> A = new() { new(1) };",
            "static readonly DateTime A = DateTime.Now;",
            "static readonly Func<int> A = () => 1;",
            "static readonly int A = 1; static C() { A = 2; }",
            "static readonly int[] A = { 1 }; void F() { A[0]++; }",
            "static readonly List<int> A = new() { 1 }; void F() => A.Add(2);",
            "static readonly int A = 1; int F() => G(in A);",
            "static readonly int A = 1; void F() { ref readonly int a = ref A; }",
        ] {
            assert!(names(body).is_empty(), "{body}");
        }
        let partial = "partial class C { static readonly int A = 1; }";
        let tree = crate::parse(partial, Language::CSharp, "test").unwrap();
        assert!(tables(tree.root_node(), partial.as_bytes()).is_empty());
    }

    #[test]
    fn each_mutant_of_a_table_has_a_value_picked_when_the_field_is_read() {
        let text = switched("class C\n{\n    static readonly int[] A = { 2 + 1 }; // why\n    int F() => A[0];\n}\n");
        assert_eq!(
            text,
            "class C
{
    static readonly int[] A__dgf = { 2 + 1 };
#line 3
private static D.Held<int[]> A__0; private static int[] A__dgf0() { return (A__0 ?? (A__0 = new D.Held<int[]>(new int[] { }))).Value; }
#line 3
private static D.Held<int[]> A__1; private static int[] A__dgf1() { return (A__1 ?? (A__1 = new D.Held<int[]>(new int[] { 2 - 1 }))).Value; }
#line 3
private static int[] A { get { switch (D.Among(0, 1)) { case 0: return A__dgf0(); case 1: return A__dgf1(); default: return A__dgf; } } } // why
    int F() => A[0];
}
"
        );
        let tree = crate::parse(&text, Language::CSharp, "test").unwrap();
        assert!(!tree.root_node().has_error(), "{text}");
    }

    #[test]
    fn a_table_over_several_lines_names_the_line_of_each_mutant() {
        let text = switched("class C\n{\n    static readonly int[] A =\n    {\n        2 + 1,\n        3 * 2,\n    };\n}\n");
        for part in [
            "#line 5\nprivate static D.Held<int[]> A__1;",
            "#line 6\nprivate static D.Held<int[]> A__2;",
            "#line 7\nprivate static int[] A {",
        ] {
            assert!(text.contains(part), "{text}");
        }
    }

    #[test]
    fn a_field_without_mutants_stays_as_it_is() {
        let source = "class C\n{\n    static readonly int A = 1;\n}\n";
        assert_eq!(switched(source), source);
    }
}
