//! What the server reads from Swift source itself, using the tree-sitter grammar:
//! where the code lenses go, and how to make SwiftUI views redraw on hot reload.

use tree_sitter::{Node, Parser, Tree};

fn parse(text: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_swift::LANGUAGE.into()).ok()?;
    parser.parse(text, None)
}

fn named_children<'t>(node: Node<'t>) -> Vec<Node<'t>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

/// Names of the attributes on a declaration: `@Test("x")` gives `Test`.
fn attributes<'a>(node: Node, src: &'a str) -> Vec<&'a str> {
    named_children(node)
        .into_iter()
        .filter(|child| child.kind() == "modifiers")
        .flat_map(named_children)
        .filter(|modifier| modifier.kind() == "attribute")
        .filter_map(|attribute| named_children(attribute).into_iter().find(|n| n.kind() == "user_type"))
        .filter_map(|user_type| last_identifier(user_type, src))
        .collect()
}

/// The last component of a type name: `SwiftUI.View` gives `View`.
fn last_identifier<'a>(node: Node, src: &'a str) -> Option<&'a str> {
    if node.kind() == "type_identifier" {
        return Some(&src[node.byte_range()]);
    }
    let last = named_children(node).into_iter().filter(|n| n.kind() == "type_identifier").last()?;
    Some(&src[last.byte_range()])
}

/// A struct, class, enum, actor or extension.
struct TypeDecl<'t, 'a> {
    name: &'a str,
    name_row: u32,
    is_extension: bool,
    conformances: Vec<&'a str>,
    attributes: Vec<&'a str>,
    body: Option<Node<'t>>,
}

fn type_decl<'t, 'a>(node: Node<'t>, src: &'a str) -> Option<TypeDecl<'t, 'a>> {
    let name_node = node.child_by_field_name("name")?;
    let is_extension = node.child(0).is_some_and(|first| first.kind() == "extension")
        || node.child_by_field_name("declaration_kind").is_some_and(|kind| &src[kind.byte_range()] == "extension")
        // An extension names an existing type, so its name is a type reference.
        || name_node.kind() == "user_type";
    Some(TypeDecl {
        name: last_identifier(name_node, src)?,
        name_row: name_node.start_position().row as u32,
        is_extension,
        conformances: named_children(node)
            .into_iter()
            .filter(|child| child.kind() == "inheritance_specifier")
            .filter_map(|spec| last_identifier(spec.child_by_field_name("inherits_from")?, src))
            .collect(),
        attributes: attributes(node, src),
        body: node.child_by_field_name("body"),
    })
}

// ---- code lenses ------------------------------------------------------------

#[derive(Debug, PartialEq)]
pub enum LensKind {
    /// An `@main` entry point.
    Main,
    /// An `XCTestCase` subclass or a `@Suite` type.
    TestType { name: String },
    /// A test function; `suite` is the enclosing type, if any. `swift_testing`
    /// functions are addressed as `name()`, XCTest methods as `name`.
    TestFunc { suite: Option<String>, name: String, swift_testing: bool },
}

#[derive(Debug, PartialEq)]
pub struct Lens {
    /// 0-based line of the declared name.
    pub line: u32,
    pub kind: LensKind,
}

pub fn scan_lenses(text: &str) -> Vec<Lens> {
    let mut lenses = Vec::new();
    if let Some(tree) = parse(text) {
        collect_lenses(tree.root_node(), text, None, &mut lenses);
    }
    lenses
}

/// `enclosing` is the type being walked: its name and whether it is an XCTestCase.
fn collect_lenses(node: Node, src: &str, enclosing: Option<(&str, bool)>, out: &mut Vec<Lens>) {
    for child in named_children(node) {
        match child.kind() {
            "class_declaration" => {
                let Some(decl) = type_decl(child, src) else { continue };
                let is_xctest = decl.conformances.contains(&"XCTestCase");
                if is_xctest || decl.attributes.contains(&"Suite") {
                    out.push(Lens { line: decl.name_row, kind: LensKind::TestType { name: decl.name.to_string() } });
                }
                if decl.attributes.contains(&"main") {
                    out.push(Lens { line: decl.name_row, kind: LensKind::Main });
                }
                if let Some(body) = decl.body {
                    collect_lenses(body, src, Some((decl.name, is_xctest)), out);
                }
            }
            "function_declaration" => {
                let Some(name_node) = child.child_by_field_name("name") else { continue };
                let name = &src[name_node.byte_range()];
                let swift_testing = attributes(child, src).contains(&"Test");
                let xctest = enclosing.is_some_and(|(_, is_xctest)| is_xctest) && name.starts_with("test");
                if swift_testing || xctest {
                    out.push(Lens {
                        line: name_node.start_position().row as u32,
                        kind: LensKind::TestFunc {
                            suite: enclosing.map(|(suite, _)| suite.to_string()),
                            name: name.to_string(),
                            swift_testing,
                        },
                    });
                }
            }
            _ => {}
        }
    }
}

/// The `--only-testing` identifier for a lens, without the leading target.
pub fn test_identifier(kind: &LensKind) -> Option<String> {
    match kind {
        LensKind::Main => None,
        LensKind::TestType { name } => Some(name.clone()),
        LensKind::TestFunc { suite, name, swift_testing } => {
            let func = if *swift_testing { format!("{name}()") } else { name.clone() };
            Some(match suite {
                Some(suite) => format!("{suite}/{func}"),
                None => func,
            })
        }
    }
}

// ---- hot reload -------------------------------------------------------------

/// A SwiftUI view that sweetpad's hot reload cannot redraw yet.
#[derive(Debug, PartialEq)]
pub struct PlainView {
    /// 0-based line of the type's name.
    pub line: u32,
    pub name: String,
    /// What the plan could not do for this view and the author has to, if anything.
    pub manual: Option<String>,
}

/// A replacement of a source range. Positions are (0-based line, UTF-16 column).
#[derive(Debug, PartialEq)]
pub struct TextEdit {
    pub start: (u32, u32),
    pub end: (u32, u32),
    pub text: String,
    start_byte: usize,
    end_byte: usize,
}

/// What it takes to make a file's SwiftUI views redraw on injection with the
/// Inject package: `import Inject`, `@ObserveInjection var inject` in each view,
/// and `.enableInjection()` on each body.
#[derive(Debug, Default, PartialEq)]
pub struct InjectionPlan {
    pub views: Vec<PlainView>,
    pub edits: Vec<TextEdit>,
}

struct Source<'a> {
    text: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> Source<'a> {
    fn new(text: &'a str) -> Self {
        let mut line_starts = vec![0];
        line_starts.extend(text.match_indices('\n').map(|(at, _)| at + 1));
        Self { text, line_starts }
    }

    fn position(&self, byte: usize) -> (u32, u32) {
        let line = self.line_starts.partition_point(|&start| start <= byte) - 1;
        let column = self.text[self.line_starts[line]..byte].encode_utf16().count();
        (line as u32, column as u32)
    }

    fn edit(&self, start_byte: usize, end_byte: usize, text: String) -> TextEdit {
        TextEdit { start: self.position(start_byte), end: self.position(end_byte), text, start_byte, end_byte }
    }

    fn insert(&self, byte: usize, text: String) -> TextEdit {
        self.edit(byte, byte, text)
    }

    fn line_start(&self, row: usize) -> usize {
        self.line_starts[row]
    }

    /// The leading whitespace of a line.
    fn indent(&self, row: usize) -> &'a str {
        let line = self.text[self.line_starts[row]..].lines().next().unwrap_or("");
        &line[..line.len() - line.trim_start().len()]
    }
}

fn collect_types<'t, 'a>(node: Node<'t>, src: &'a str, out: &mut Vec<TypeDecl<'t, 'a>>) {
    for child in named_children(node) {
        if child.kind() == "class_declaration" {
            if let Some(decl) = type_decl(child, src) {
                if let Some(body) = decl.body {
                    collect_types(body, src, out);
                }
                out.push(decl);
            }
        }
    }
}

/// The `body` property of a type declaration, if it declares one.
fn body_property<'t>(decl: &TypeDecl<'t, '_>, src: &str) -> Option<Node<'t>> {
    named_children(decl.body?).into_iter().find(|member| {
        member.kind() == "property_declaration"
            && member.child_by_field_name("name").is_some_and(|name| src[name.byte_range()].trim() == "body")
            && member.child_by_field_name("computed_value").is_some()
    })
}

fn is_return(node: Node, src: &str) -> bool {
    node.kind() == "control_transfer_statement" && src[node.byte_range()].starts_with("return")
}

/// True when a `return` sits below `node` in the same function, that is, not
/// inside a closure or a nested function, which have their own returns.
fn has_nested_return(node: Node, src: &str) -> bool {
    named_children(node).into_iter().any(|child| match child.kind() {
        "lambda_literal" | "function_declaration" | "class_declaration" => false,
        _ => is_return(child, src) || has_nested_return(child, src),
    })
}

const DECLARATIONS: &[&str] = &["property_declaration", "function_declaration", "class_declaration", "typealias_declaration", "comment", "multiline_comment"];
/// Statements a modifier cannot be appended to; they need a `Group` around them.
const BRANCHING: &[&str] = &["if_statement", "switch_statement", "for_statement", "while_statement", "repeat_while_statement", "do_statement", "directive", "diagnostic"];

/// The edit that puts `.enableInjection()` on a view's body, or why there is none.
fn modifier_edit(property: Node, source: &Source) -> Result<TextEdit, &'static str> {
    let src = source.text;
    let computed = property.child_by_field_name("computed_value").ok_or("its body is not a computed property")?;
    let statements = named_children(computed)
        .into_iter()
        .find(|child| child.kind() == "statements")
        .ok_or("its body uses an explicit getter or is empty")?;
    if statements.has_error() {
        return Err("its body could not be parsed");
    }
    let all = named_children(statements);
    let body_row = property.start_position().row;

    // An explicit `return`: the modifier belongs on the returned expression.
    let returns: Vec<&Node> = all.iter().filter(|statement| is_return(**statement, src)).collect();
    let nested = all.iter().any(|statement| !is_return(*statement, src) && has_nested_return(*statement, src));
    if returns.len() > 1 || nested {
        return Err("its body returns from several places");
    }
    if let Some(statement) = returns.first() {
        let result = statement.child_by_field_name("result").ok_or("its body returns nothing")?;
        return Ok(append_modifier(result, statement.start_position().row, source));
    }

    let views: Vec<Node> = all.into_iter().skip_while(|statement| DECLARATIONS.contains(&statement.kind())).collect();
    let (Some(first), Some(last)) = (views.first(), views.last()) else {
        return Err("its body has no view expression");
    };
    if views.iter().any(|statement| statement.kind() == "guard_statement") {
        return Err("its body uses guard");
    }
    if views.len() == 1 && !BRANCHING.contains(&first.kind()) {
        return Ok(append_modifier(*first, first.start_position().row, source));
    }

    // Several views, or a branch: wrap them in a Group, which takes the modifier.
    let first_row = first.start_position().row;
    if first_row == body_row {
        return Err("its body is written on one line");
    }
    let indent = source.indent(first_row);
    let unit = indent.strip_prefix(source.indent(body_row)).filter(|unit| !unit.is_empty()).unwrap_or("    ");
    let mut wrapped = String::from("Group {\n");
    for (index, line) in src[first.start_byte()..last.end_byte()].lines().enumerate() {
        if !line.trim().is_empty() {
            // The first line starts after its indentation; the others still carry theirs.
            wrapped.push_str(if index == 0 { indent } else { "" });
            wrapped.push_str(unit);
            wrapped.push_str(line);
        }
        wrapped.push('\n');
    }
    wrapped.push_str(&format!("{indent}}}\n{indent}.enableInjection()"));
    Ok(source.edit(first.start_byte(), last.end_byte(), wrapped))
}

/// Appends the modifier to an expression: on its own line, aligned with the
/// expression's existing modifier chain, or inline for a one-line body.
fn append_modifier(expression: Node, statement_row: usize, source: &Source) -> TextEdit {
    let (start_row, end_row) = (expression.start_position().row, expression.end_position().row);
    let one_line_body = source.text[source.line_start(statement_row)..expression.start_byte()].contains('{');
    let text = if one_line_body && start_row == end_row {
        ".enableInjection()".to_string()
    } else {
        // A chain's closing line (`}` or `.padding()`) carries the indentation to match.
        let indent = if end_row > start_row { source.indent(end_row) } else { source.indent(statement_row) };
        format!("\n{indent}.enableInjection()")
    };
    source.insert(expression.end_byte(), text)
}

/// The edit that adds the `@ObserveInjection` property as a type's first member.
fn property_edit(decl: &TypeDecl, source: &Source) -> Result<TextEdit, &'static str> {
    let body = decl.body.ok_or("it has no body")?;
    let first = named_children(body).into_iter().next().ok_or("it has no members")?;
    let row = first.start_position().row;
    if row == body.start_position().row {
        return Err("it is written on one line");
    }
    let indent = source.indent(row);
    Ok(source.insert(source.line_start(row), format!("{indent}@ObserveInjection var inject\n\n")))
}

pub fn plan_injection(text: &str) -> InjectionPlan {
    let mut plan = InjectionPlan::default();
    let Some(tree) = parse(text) else { return plan };
    let source = Source::new(text);
    let mut types = Vec::new();
    collect_types(tree.root_node(), text, &mut types);

    for view in types.iter().filter(|decl| decl.conformances.contains(&"View")) {
        let same_type: Vec<&TypeDecl> = types.iter().filter(|decl| decl.name == view.name).collect();
        // A stored property cannot live in an extension: it goes in the declaration.
        let declaration = same_type.iter().find(|decl| !decl.is_extension);
        let body = body_property(view, text).or_else(|| same_type.iter().find_map(|decl| body_property(decl, text)));

        let mut manual = Vec::new();
        let mut edits = Vec::new();
        let has_property = |decl: &TypeDecl| {
            decl.body.is_some_and(|body| {
                named_children(body).into_iter().any(|member| attributes(member, text).contains(&"ObserveInjection"))
            })
        };
        // With the declaration in another file there is no telling whether the
        // property is there, so only the modifier is checked.
        if let Some(declaration) = declaration.filter(|decl| !has_property(decl)) {
            match property_edit(declaration, &source) {
                Ok(edit) => edits.push(edit),
                Err(reason) => manual.push(format!("add `@ObserveInjection var inject` by hand ({reason})")),
            }
        }
        match body {
            Some(body) if text[body.byte_range()].contains(".enableInjection()") => {}
            Some(body) => match modifier_edit(body, &source) {
                Ok(edit) => edits.push(edit),
                Err(reason) => manual.push(format!("add `.enableInjection()` by hand ({reason})")),
            },
            None => {} // The body is in another file; that file gets its own hint.
        }
        if edits.is_empty() && manual.is_empty() {
            continue;
        }
        plan.edits.extend(edits);
        plan.views.push(PlainView {
            line: view.name_row,
            name: view.name.to_string(),
            manual: (!manual.is_empty()).then(|| manual.join("; ")),
        });
    }

    let imports: Vec<Node> = named_children(tree.root_node()).into_iter().filter(|n| n.kind() == "import_declaration").collect();
    let imported = imports.iter().any(|import| text[import.byte_range()].split_whitespace().last() == Some("Inject"));
    if !plan.edits.is_empty() && !imported {
        let row = imports.last().map_or(0, |import| import.end_position().row + 1).min(source.line_starts.len() - 1);
        plan.edits.push(source.insert(source.line_start(row), "import Inject\n".to_string()));
    }
    plan.edits.sort_by_key(|edit| edit.start_byte);
    plan.views.sort_by_key(|view| view.line);
    plan
}

/// `text` with `edits` made, for writing a file the editor does not have open.
pub fn apply(text: &str, edits: &[TextEdit]) -> String {
    let mut ordered: Vec<&TextEdit> = edits.iter().collect();
    ordered.sort_by_key(|edit| std::cmp::Reverse(edit.start_byte));
    let mut out = text.to_string();
    for edit in ordered {
        out.replace_range(edit.start_byte..edit.end_byte, &edit.text);
    }
    out
}

// ---- Swift manifests ----------------------------------------------------------

/// The labelled arguments of a call, in order.
fn call_arguments<'t, 'a>(call: Node<'t>, src: &'a str) -> Vec<(&'a str, Node<'t>)> {
    named_children(call)
        .into_iter()
        .filter(|child| child.kind() == "call_suffix")
        .flat_map(named_children)
        .filter(|child| child.kind() == "value_arguments")
        .flat_map(named_children)
        .filter_map(|argument| {
            let label = argument.child_by_field_name("name")?;
            Some((&src[label.byte_range()], argument))
        })
        .collect()
}

fn collect_calls<'t>(node: Node<'t>, out: &mut Vec<Node<'t>>) {
    if node.kind() == "call_expression" {
        out.push(node);
    }
    for child in named_children(node) {
        collect_calls(child, out);
    }
}

/// Adds `element` to the array argument `label` of the first call that `wanted`
/// accepts, given the call's callee and its labelled arguments as source text.
/// The argument is created when the call lacks it, ahead of the first argument
/// named in `later`, because Swift wants labelled arguments in declaration order.
/// Returns `None` when no call matches and the text unchanged when the array
/// already holds `element`.
pub fn add_to_call_array(
    text: &str,
    wanted: impl Fn(&str, &[(&str, &str)]) -> bool,
    label: &str,
    element: &str,
    later: &[&str],
) -> Option<String> {
    let tree = parse(text)?;
    let source = Source::new(text);
    let mut calls = Vec::new();
    collect_calls(tree.root_node(), &mut calls);
    let call = calls.into_iter().find(|call| {
        let callee = call.named_child(0).map(|callee| &text[callee.byte_range()]).unwrap_or("");
        let arguments: Vec<(&str, &str)> = call_arguments(*call, text)
            .into_iter()
            .filter_map(|(name, argument)| Some((name, &text[argument.child_by_field_name("value")?.byte_range()])))
            .collect();
        wanted(callee, &arguments)
    })?;
    let arguments = call_arguments(call, text);
    let indent_at = |node: Node| source.indent(node.start_position().row).to_string();

    if let Some((_, argument)) = arguments.iter().find(|(name, _)| *name == label) {
        let array = argument.child_by_field_name("value").filter(|value| value.kind() == "array_literal")?;
        if text[array.byte_range()].contains(element) {
            return Some(text.to_string());
        }
        let first = array.named_child(0);
        let insertion = match first {
            // One element per line: take a line of its own, indented like the others.
            Some(first) if first.start_position().row != array.start_position().row => {
                format!("\n{}{element},", indent_at(first))
            }
            Some(_) => format!("{element}, "),
            None => element.to_string(),
        };
        return Some(apply(text, &[source.insert(array.start_byte() + 1, insertion)]));
    }

    let new_argument = format!("{label}: [{element}]");
    let edit = match arguments.iter().find(|(name, _)| later.contains(name)) {
        Some((_, following)) => {
            let own_line = following.start_position().row != call.start_position().row;
            let separator = if own_line { format!(",\n{}", indent_at(*following)) } else { ", ".to_string() };
            source.insert(following.start_byte(), format!("{new_argument}{separator}"))
        }
        None => {
            let (_, last) = arguments.last()?;
            let own_line = last.start_position().row != call.start_position().row;
            let separator = if own_line { format!(",\n{}", indent_at(*last)) } else { ", ".to_string() };
            source.insert(last.end_byte(), format!("{separator}{new_argument}"))
        }
    };
    Some(apply(text, &[edit]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_arrays() {
        let is_target = |callee: &str, arguments: &[(&str, &str)]| {
            callee == ".target" && arguments.contains(&("name", "\"App\"")) && arguments.iter().any(|(name, _)| *name == "product")
        };
        let add = |text: &str| add_to_call_array(text, is_target, "dependencies", ".external(name: \"Inject\")", &["settings", "metadata"]);

        // No dependencies yet: the argument goes before `settings`, on its own line.
        let manifest = "\
let project = Project(
    targets: [
        .target(
            name: \"App\",
            product: .app,
            settings: nil
        ),
        .target(name: \"AppTests\", product: .unitTests, dependencies: [.target(name: \"App\")]),
    ]
)
";
        let added = add(manifest).unwrap();
        assert!(added.contains("            product: .app,\n            dependencies: [.external(name: \"Inject\")],\n            settings: nil\n"), "{added}");
        // The reference to App in the test target's dependencies is not the target itself.
        assert!(added.contains("dependencies: [.target(name: \"App\")]"));
        assert_eq!(add(&added).unwrap(), added, "adding twice changes nothing");

        let trailing = add("x(targets: [.target(\n    name: \"App\",\n    product: .app\n)])").unwrap();
        assert!(trailing.contains("    product: .app,\n    dependencies: [.external(name: \"Inject\")]\n)"), "{trailing}");

        let inline = add("x(targets: [.target(name: \"App\", product: .app, dependencies: [.sdk(name: \"a\")])])").unwrap();
        assert!(inline.contains("dependencies: [.external(name: \"Inject\"), .sdk(name: \"a\")]"), "{inline}");

        let listed = add("x(targets: [.target(name: \"App\", product: .app, dependencies: [\n    .sdk(name: \"a\"),\n])])").unwrap();
        assert!(listed.contains("dependencies: [\n    .external(name: \"Inject\"),\n    .sdk(name: \"a\"),\n]"), "{listed}");

        assert_eq!(add("x(targets: [.target(name: \"Other\", product: .app)])"), None);
    }

    #[test]
    fn lenses() {
        let source = "\
import XCTest
final class SampleTests: XCTestCase {
    func testPasses() { }
    func helper() { }
    override class func setUp() { }
}

@Suite(\"maths\")
struct Maths {
    @Test func adds() { }
    @Test(\"named\")
    func subtracts() { }
}

@Test func bare() async throws { }

@main
struct App { }
";
        let found: Vec<(u32, Option<String>)> =
            scan_lenses(source).iter().map(|lens| (lens.line, test_identifier(&lens.kind))).collect();
        assert_eq!(
            found,
            vec![
                (1, Some("SampleTests".into())),
                (2, Some("SampleTests/testPasses".into())),
                (8, Some("Maths".into())),
                (9, Some("Maths/adds()".into())),
                (11, Some("Maths/subtracts()".into())),
                (14, Some("bare()".into())),
                (17, None),
            ]
        );
    }

    #[test]
    fn single_expression_and_split_declaration() {
        let source = "\
import SwiftUI

struct Home:
    View,
    Equatable
{
    @State private var count = 0

    var body: some View {
        VStack {
            Text(\"{ not a brace }\") // }
        }
        .padding()
    }
}

struct Inline: View {
    var body: some View { Text(\"é\") }
}

struct Model: Codable { var id: Int }
";
        let plan = plan_injection(source);
        let expected = "\
import SwiftUI
import Inject

struct Home:
    View,
    Equatable
{
    @ObserveInjection var inject

    @State private var count = 0

    var body: some View {
        VStack {
            Text(\"{ not a brace }\") // }
        }
        .padding()
        .enableInjection()
    }
}

struct Inline: View {
    @ObserveInjection var inject

    var body: some View { Text(\"é\").enableInjection() }
}

struct Model: Codable { var id: Int }
";
        assert_eq!(apply(source, &plan.edits), expected);
        assert!(plan.views.iter().all(|view| view.manual.is_none()));
        // Columns are UTF-16: the insert follows `Text("é")`, where é is two bytes.
        let inline = plan.edits.iter().find(|edit| edit.text == ".enableInjection()").unwrap();
        assert_eq!(inline.start, (17, 35)); // byte column 36
        assert_eq!(plan_injection(expected), InjectionPlan::default());
    }

    #[test]
    fn branches_returns_and_extensions() {
        let source = "\
import SwiftUI
import Inject

struct Branching: View {
    @ObserveInjection var inject

    var body: some View {
        let title = \"x\"
        if flag {
            Text(title)
        } else {
            EmptyView()
        }
    }
}

struct Pair: View {
    @ObserveInjection var inject

    var body: some View {
        Text(\"a\")

        Text(\"b\")
    }
}

struct Detail {
    let id: Int
}

extension Detail: SwiftUI.View {
    var body: some View {
        return Text(\"a\")
            .padding()
    }
}

extension Elsewhere: View {
    var body: some View {
        guard ready else { return AnyView(EmptyView()) }
        return AnyView(Text(\"x\"))
    }
}
";
        let plan = plan_injection(source);
        let expected = "\
import SwiftUI
import Inject

struct Branching: View {
    @ObserveInjection var inject

    var body: some View {
        let title = \"x\"
        Group {
            if flag {
                Text(title)
            } else {
                EmptyView()
            }
        }
        .enableInjection()
    }
}

struct Pair: View {
    @ObserveInjection var inject

    var body: some View {
        Group {
            Text(\"a\")

            Text(\"b\")
        }
        .enableInjection()
    }
}

struct Detail {
    @ObserveInjection var inject

    let id: Int
}

extension Detail: SwiftUI.View {
    var body: some View {
        return Text(\"a\")
            .padding()
            .enableInjection()
    }
}
";
        let applied = apply(source, &plan.edits);
        assert!(applied.starts_with(expected), "{applied}");

        let manual: Vec<(&str, bool)> = plan.views.iter().map(|view| (view.name.as_str(), view.manual.is_some())).collect();
        assert_eq!(manual, vec![("Branching", false), ("Pair", false), ("Detail", false), ("Elsewhere", true)]);
        // Only the view that returns from several places is left.
        let again = plan_injection(&applied);
        assert!(again.edits.is_empty());
        assert_eq!(again.views.len(), 1);
    }
}
