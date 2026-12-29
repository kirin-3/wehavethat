//! Splits source files into functions.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash as _, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tree_sitter::{Language, Node, Parser};

/// Put this in a comment in or right above a function to keep it out of every report.
pub const MARKER: &str = "wehavethat: intended";

/// Files larger than this are bundles or data, not code someone wrote.
const MAX_FILE: usize = 2_000_000;

pub type Hash = [u8; 16];

/// Functions are only compared within a group, because code can't be shared across them.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Group {
    Python,
    Js,
    Rust,
}

#[derive(Debug)]
pub struct Func {
    pub path: Arc<str>,
    pub name: String,
    /// The class, impl or object the function belongs to, or "".
    pub owner: String,
    pub line: usize,
    pub end: usize,
    pub group: Group,
    pub code: String,
    /// A hash of `code`, under which its vector is stored.
    pub key: Hash,
    /// Code tokens, without comments and docstrings.
    pub tokens: usize,
    /// Changes when the code changes, but not when only comments, layout or the name do.
    pub body: Hash,
    /// What the function works with: the names it takes from outside and off other things,
    /// and the words and numbers written in it. Its own variables aren't in here, because
    /// a copy often names them differently. Hashed and sorted.
    pub uses: Vec<u64>,
    /// The variables from outside that it changes, like the state of a component. Functions
    /// that change different ones can't stand in for each other. Hashed and sorted.
    pub changes: Vec<u64>,
    /// The trait whose method this is, as in `impl Trait for Type`, or "".
    pub implements: String,
    /// Nothing to reuse: an empty, abstract or constant function, or one that only passes
    /// its parameters on.
    pub stub: bool,
    pub test: bool,
    pub intended: bool,
}

#[derive(Clone, Copy)]
enum Lang {
    Python,
    Js,
    Ts,
    Tsx,
    Rust,
    Vue,
}

fn lang_of(path: &str) -> Option<Lang> {
    let ext = path.rsplit_once('.')?.1;
    Some(match ext {
        "py" => Lang::Python,
        "js" | "mjs" | "cjs" | "jsx" => Lang::Js,
        "ts" | "mts" | "cts" => Lang::Ts,
        "tsx" => Lang::Tsx,
        "rs" => Lang::Rust,
        "vue" => Lang::Vue,
        _ => return None,
    })
}

pub fn is_source(path: &str) -> bool {
    lang_of(path).is_some() && !path.ends_with(".d.ts") && !path.contains(".min.")
}

pub fn is_test_path(path: &str) -> bool {
    let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
    let stem = file.split('.').next().unwrap_or(file);
    dir.split('/').any(|d| {
        matches!(
            d,
            "test" | "tests" | "__tests__" | "e2e" | "testdata" | "fixtures"
        )
    }) || stem.starts_with("test_")
        || stem.ends_with("_test")
        || matches!(stem, "conftest" | "test" | "tests")
        || file.contains(".test.")
        || file.contains(".spec.")
}

pub fn parse(path: &str, src: &str) -> Vec<Func> {
    let Some(lang) = lang_of(path) else {
        return vec![];
    };
    if src.len() > MAX_FILE {
        return vec![];
    }
    let path: Arc<str> = path.into();
    let mut out = vec![];
    if let Lang::Vue = lang {
        for script in vue_scripts(src) {
            let lines = src[..script.start].matches('\n').count();
            parse_part(
                &path,
                &src[script.start..script.end],
                script.lang,
                lines,
                &mut out,
            );
        }
    } else {
        parse_part(&path, src, lang, 0, &mut out);
    }
    out.sort_by_key(|f| (f.line, f.end));
    out
}

struct Script {
    start: usize,
    end: usize,
    lang: Lang,
}

/// The `<script>` blocks of a Vue file. They sit at the top level, so a tag inside the
/// template or a string is skipped by only looking at the start of a line.
fn vue_scripts(src: &str) -> Vec<Script> {
    let mut out = vec![];
    let mut pos = 0;
    while let Some(i) = src[pos..].find("<script").map(|i| i + pos) {
        pos = i + "<script".len();
        let line_start = i == 0 || src.as_bytes()[i - 1] == b'\n';
        let boundary = src[pos..].starts_with(|c: char| c == '>' || c.is_whitespace());
        if !line_start || !boundary {
            continue;
        }
        let mut quote = None;
        let Some(tag_end) = src[pos..]
            .char_indices()
            .find_map(|(n, c)| match (quote, c) {
                (None, '>') => Some(pos + n),
                (None, '"' | '\'') => {
                    quote = Some(c);
                    None
                }
                (Some(q), c) if q == c => {
                    quote = None;
                    None
                }
                _ => None,
            })
        else {
            break;
        };
        let attrs = &src[pos..tag_end];
        let start = tag_end + 1;
        if attrs.trim_end().ends_with('/') {
            continue;
        }
        let Some(end) = src[start..].find("</script").map(|n| n + start) else {
            break;
        };
        let has = |lang: &str| {
            attrs.contains(&format!("lang=\"{lang}\"")) || attrs.contains(&format!("lang='{lang}'"))
        };
        let lang = if has("ts") {
            Lang::Ts
        } else if has("tsx") {
            Lang::Tsx
        } else {
            Lang::Js
        };
        out.push(Script { start, end, lang });
        pos = end;
    }
    out
}

fn language_of(lang: Lang) -> (Language, Group) {
    match lang {
        Lang::Python => (tree_sitter_python::LANGUAGE.into(), Group::Python),
        Lang::Js | Lang::Vue => (tree_sitter_javascript::LANGUAGE.into(), Group::Js),
        Lang::Ts => (
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Group::Js,
        ),
        Lang::Tsx => (tree_sitter_typescript::LANGUAGE_TSX.into(), Group::Js),
        Lang::Rust => (tree_sitter_rust::LANGUAGE.into(), Group::Rust),
    }
}

/// The parts of a function that could be a function of their own: every run of statements
/// in it that has at least `min_tokens` and is at most nine tenths of it. That can be the whole
/// body, because a copy with other parameters is alike only there. Each comes as a `Func`
/// with the lines, the code and the uses of that part.
pub fn pieces(func: &Func, min_tokens: usize) -> Vec<Func> {
    let lang = lang_of(&func.path).unwrap_or(Lang::Ts);
    // A script in a .vue file can be either, and TypeScript reads both.
    let lang = if let Lang::Vue = lang { Lang::Ts } else { lang };
    let (language, group) = language_of(lang);
    let mut parser = Parser::new();
    parser
        .set_language(&language)
        .expect("grammar matches the parser");
    if let Some(out) = pieces_in(&mut parser, func, &func.code, 0, min_tokens) {
        return out;
    }
    if group != Group::Js {
        return vec![];
    }
    // A method doesn't parse outside of a class.
    let class = format!("class X {{\n{}\n}}", func.code);
    pieces_in(&mut parser, func, &class, 1, min_tokens).unwrap_or_default()
}

/// `None` if the source can't be read. It starts `extra` lines above the function.
fn pieces_in(
    parser: &mut Parser,
    func: &Func,
    src: &str,
    extra: usize,
    min_tokens: usize,
) -> Option<Vec<Func>> {
    /// More statements than this are a list of steps, not one job.
    const MAX_RUN: usize = 8;
    let tree = parser.parse(src, None)?;
    if tree.root_node().has_error() {
        return None;
    }
    let node = first_function(tree.root_node())?;
    let walk = Walk {
        path: &func.path,
        src,
        group: func.group,
        line0: 0,
        out: &mut vec![],
    };
    let own = walk.own_names(node);
    let mut out = vec![];
    let mut stack = vec![node.child_by_field_name("body")?];
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        let children: Vec<_> = node.named_children(&mut cursor).collect();
        stack.extend(&children);
        if !matches!(node.kind(), "block" | "statement_block") {
            continue;
        }
        let steps: Vec<_> = children
            .into_iter()
            .filter(|n| !n.kind().contains("comment"))
            .map(|n| (n, walk.contents(n, &own)))
            .collect();
        for from in 0..steps.len() {
            let (mut uses, mut changes, mut tokens) = (vec![], vec![], 0);
            for (last, step) in steps[from..].iter().take(MAX_RUN) {
                uses.extend(&step.0);
                changes.extend(&step.1);
                tokens += step.2;
                // Nearly all of the function is no part of it.
                if tokens * 10 > func.tokens * 9 {
                    break;
                }
                if tokens < min_tokens {
                    continue;
                }
                let first = steps[from].0;
                let code = dedent_range(src, first.start_byte(), last.end_byte());
                let key = short(Sha256::digest(&code));
                let mut piece = Func {
                    path: func.path.clone(),
                    name: func.name.clone(),
                    owner: func.owner.clone(),
                    line: func.line + first.start_position().row - extra,
                    end: func.line + last.end_position().row - extra,
                    group: func.group,
                    code,
                    key,
                    tokens,
                    body: key,
                    uses: uses.clone(),
                    changes: changes.clone(),
                    implements: func.implements.clone(),
                    stub: false,
                    test: func.test,
                    intended: func.intended,
                };
                for list in [&mut piece.uses, &mut piece.changes] {
                    list.sort_unstable();
                    list.dedup();
                }
                out.push(piece);
            }
        }
    }
    Some(out)
}

fn first_function(root: Node) -> Option<Node> {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let function = matches!(
            node.kind(),
            "function_definition"
                | "function_item"
                | "function_declaration"
                | "generator_function_declaration"
                | "method_definition"
                | "arrow_function"
                | "function_expression"
                | "generator_function"
        );
        if function && node.child_by_field_name("body").is_some() {
            return Some(node);
        }
        let from = stack.len();
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
        stack[from..].reverse();
    }
    None
}

fn parse_part(path: &Arc<str>, src: &str, lang: Lang, line0: usize, out: &mut Vec<Func>) {
    let (language, group) = language_of(lang);
    let mut parser = Parser::new();
    parser
        .set_language(&language)
        .expect("grammar matches the parser");
    let Some(tree) = parser.parse(src, None) else {
        return;
    };
    let mut walk = Walk {
        path,
        src,
        group,
        line0,
        out,
    };
    walk.visit(tree.root_node(), is_test_path(path));
}

struct Walk<'a> {
    path: &'a Arc<str>,
    src: &'a str,
    group: Group,
    line0: usize,
    out: &'a mut Vec<Func>,
}

/// What a node needs to know about the nodes above and before it. It is handed down,
/// because asking the tree for a parent or sibling gets slow in a big file.
#[derive(Clone)]
struct Around<'t> {
    /// The class, impl or object the node is in.
    owner: Rc<str>,
    /// The trait, in `impl Trait for Type`.
    implements: Rc<str>,
    test: bool,
    /// A comment right above says the copy is intended.
    intended: bool,
    /// The definition a function without its own name takes its name from.
    named_by: Option<NamedBy<'t>>,
}

/// `const f = …`, `f: …`, `x.f = …` or a class field.
#[derive(Clone, Copy)]
struct NamedBy<'t> {
    /// Missing in `export default () => …`.
    name: Option<Node<'t>>,
    whole: Node<'t>,
    /// The function is an argument, as in `const f = computed(() => …)`.
    in_call: bool,
}

impl Walk<'_> {
    /// Uses its own stack, because generated code can nest deeper than ours allows.
    fn visit(&mut self, root: Node, test: bool) {
        let mut stack = vec![(
            root,
            Around {
                owner: "".into(),
                implements: "".into(),
                test,
                intended: false,
                named_by: None,
            },
        )];
        while let Some((node, around)) = stack.pop() {
            let mut owner = around.owner.clone();
            let mut implements = around.implements.clone();
            match node.kind() {
                "class_definition"
                | "class_declaration"
                | "class"
                | "trait_item"
                | "abstract_class_declaration" => {
                    if let Some(name) = node.child_by_field_name("name") {
                        owner = self.text(name).into();
                    }
                }
                "impl_item" => {
                    if let Some(name) = node.child_by_field_name("type") {
                        owner = self.text(name).into();
                    }
                    let name = node.child_by_field_name("trait");
                    implements = name.map_or("", |n| short_name(self.text(n))).into();
                }
                _ => {
                    if self.function(node, &around) {
                        owner = "".into();
                        implements = "".into();
                    }
                }
            }
            // `// comment` above `export const f = …` still belongs to f.
            let wraps = matches!(
                node.kind(),
                "export_statement"
                    | "lexical_declaration"
                    | "variable_declaration"
                    | "variable_declarator"
                    | "expression_statement"
                    | "assignment_expression"
                    | "decorated_definition"
                    | "public_field_definition"
                    | "field_definition"
                    | "pair"
                    | "call_expression"
                    | "arguments"
            );
            let from = stack.len();
            let mut intended = false;
            let mut test = around.test;
            let mut first = true;
            let mut cursor = node.walk();
            let mut more = cursor.goto_first_child();
            while more {
                let child = cursor.node();
                if child.kind().contains("comment") {
                    intended |= self.text(child).contains(MARKER);
                } else if child.kind() == "attribute_item" {
                    test |= marks_test(self.text(child));
                } else if child.is_named() {
                    let named_by = named_by(node, cursor.field_name(), first, &around);
                    stack.push((
                        child,
                        Around {
                            owner: owner.clone(),
                            implements: implements.clone(),
                            test,
                            intended: intended || wraps && around.intended,
                            named_by,
                        },
                    ));
                    first = false;
                    intended = false;
                    test = around.test;
                }
                more = cursor.goto_next_sibling();
            }
            // The first child is up next, which keeps the functions in order.
            stack[from..].reverse();
        }
    }

    fn text(&self, node: Node) -> &str {
        &self.src[node.byte_range()]
    }

    /// Records the node if it is a function with a name and a body. Callbacks without a
    /// name belong to the function around them.
    fn function(&mut self, node: Node, around: &Around) -> bool {
        let (name, whole) = match node.kind() {
            "function_definition"
            | "function_item"
            | "function_declaration"
            | "generator_function_declaration"
            | "method_definition" => (node.child_by_field_name("name"), node),
            "arrow_function" | "function_expression" | "generator_function" => {
                match around.named_by {
                    Some(by) => (by.name, by.whole),
                    None => return false,
                }
            }
            _ => return false,
        };
        let Some(body) = node.child_by_field_name("body") else {
            return false;
        };
        let name = name.map_or("default", |n| self.text(n)).to_string();
        let docstring = docstring(body);
        let mut tokens = 0;
        let mut hasher = Sha256::new();
        let mut intended = around.intended;
        let own = self.own_names(node);
        let mut uses = vec![];
        let mut changes = vec![];
        let mut stack = vec![node];
        while let Some(n) = stack.pop() {
            if n.kind().contains("comment") {
                intended |= self.text(n).contains(MARKER);
                continue;
            }
            if Some(n) == docstring {
                continue;
            }
            if n.start_byte() >= body.start_byte() {
                self.uses(n, &own, &mut uses);
                changes.extend(self.changed(n, &own));
            }
            // A string counts as one token, whatever is in it.
            if n.child_count() == 0 || is_string(n) {
                let text = self.text(n).trim();
                if text.is_empty() {
                    continue;
                }
                tokens += 1;
                let own_name = n.start_byte() < body.start_byte() && text == name;
                hasher.update(if own_name { "" } else { text });
                hasher.update([0]);
            } else {
                let from = stack.len();
                let mut cursor = n.walk();
                stack.extend(n.children(&mut cursor));
                stack[from..].reverse();
            }
        }
        for list in [&mut uses, &mut changes] {
            list.sort_unstable();
            list.dedup();
        }
        let code = dedent(self.src, whole);
        self.out.push(Func {
            path: self.path.clone(),
            owner: around.owner.to_string(),
            line: self.line0 + whole.start_position().row + 1,
            end: self.line0 + whole.end_position().row + 1,
            group: self.group,
            key: short(Sha256::digest(&code)),
            code,
            tokens,
            body: short(hasher.finalize()),
            uses,
            changes,
            implements: around.implements.to_string(),
            stub: is_stub(body, docstring),
            test: around.test,
            intended,
            name,
        });
        true
    }
}

impl Walk<'_> {
    /// Adds what a node contributes to `Func::uses`.
    fn uses(&self, node: Node, own: &HashSet<&str>, uses: &mut Vec<u64>) {
        let mut add = |kind: u8, text: &str| uses.push(hash(kind, text));
        const NAME: u8 = 0;
        const WORD: u8 = 1;
        match node.kind() {
            "identifier" if !own.contains(self.text(node)) => add(NAME, self.text(node)),
            // `x.name` and `{ name: … }`
            "property_identifier" | "shorthand_property_identifier" | "field_identifier" => {
                add(NAME, self.text(node));
            }
            "attribute" => {
                if let Some(name) = node.child_by_field_name("attribute") {
                    add(NAME, self.text(name));
                }
            }
            _ if is_string(node)
                || matches!(node.kind(), "string_fragment" | "string_content" | "regex") =>
            {
                let words = self.text(node).split(|c: char| !c.is_alphanumeric());
                for word in words.filter(|w| !w.is_empty()) {
                    add(WORD, &word.to_lowercase());
                }
            }
            "integer" | "float" | "number" | "integer_literal" | "float_literal" => {
                // Everything uses 0 and 1.
                if !matches!(self.text(node), "0" | "1") {
                    add(WORD, self.text(node));
                }
            }
            _ => {}
        }
    }

    /// What a statement uses, what it changes, and how many tokens it has.
    fn contents(&self, node: Node, own: &HashSet<&str>) -> (Vec<u64>, Vec<u64>, usize) {
        let (mut uses, mut changes, mut tokens) = (vec![], vec![], 0);
        let mut stack = vec![node];
        while let Some(node) = stack.pop() {
            if node.kind().contains("comment") {
                continue;
            }
            self.uses(node, own, &mut uses);
            changes.extend(self.changed(node, own));
            if node.child_count() == 0 || is_string(node) {
                tokens += 1;
            } else {
                let mut cursor = node.walk();
                stack.extend(node.children(&mut cursor));
            }
        }
        (uses, changes, tokens)
    }

    /// The variable from outside that `open.value = 1`, `count += 1` or `list[0] = x` changes.
    fn changed(&self, node: Node, own: &HashSet<&str>) -> Option<u64> {
        let field = match node.kind() {
            "assignment"
            | "augmented_assignment"
            | "assignment_expression"
            | "augmented_assignment_expression"
            | "compound_assignment_expr" => "left",
            "update_expression" => "argument",
            _ => return None,
        };
        let mut target = node.child_by_field_name(field)?;
        while target.kind() != "identifier" {
            target = ["object", "value", "expression"]
                .iter()
                .find_map(|field| target.child_by_field_name(field))?;
        }
        let name = self.text(target);
        (!own.contains(name)).then(|| hash(0, name))
    }

    /// The parameters and variables of a function, and of the functions inside it.
    fn own_names(&self, func: Node) -> HashSet<&str> {
        let mut own = HashSet::new();
        let mut stack = vec![(func, false)];
        while let Some((node, binds)) = stack.pop() {
            let name = matches!(
                node.kind(),
                "identifier" | "shorthand_property_identifier_pattern"
            );
            if binds && name {
                own.insert(self.text(node));
            }
            // `x.a = 1` and `x[i] = 1` don't make a variable.
            let binds = binds && !matches!(node.kind(), "attribute" | "subscript");
            let mut cursor = node.walk();
            let mut more = cursor.goto_first_child();
            while more {
                let child = cursor.node();
                let field = cursor.field_name().unwrap_or("");
                let new = match node.kind() {
                    "assignment" | "for_statement" | "for_in_clause" | "for_in_statement" => {
                        field == "left"
                    }
                    "variable_declarator" | "named_expression" | "function_declaration" => {
                        field == "name"
                    }
                    "let_declaration" | "for_expression" | "let_condition" | "match_arm" => {
                        field == "pattern"
                    }
                    "arrow_function" | "catch_clause" => field == "parameter",
                    "as_pattern" => field == "alias",
                    _ => false,
                };
                let params = matches!(
                    child.kind(),
                    "parameters" | "lambda_parameters" | "formal_parameters" | "closure_parameters"
                );
                stack.push((child, binds || new || params));
                more = cursor.goto_next_sibling();
            }
        }
        own
    }
}

/// The name that `node` gives to a function in the child at `field`.
fn named_by<'t>(
    node: Node<'t>,
    field: Option<&str>,
    first: bool,
    around: &Around<'t>,
) -> Option<NamedBy<'t>> {
    let new = |name_field: &str| {
        Some(NamedBy {
            name: node.child_by_field_name(name_field),
            whole: node,
            in_call: false,
        })
    };
    match (node.kind(), field) {
        ("variable_declarator" | "public_field_definition", Some("value")) => new("name"),
        ("field_definition", Some("value")) => new("property"),
        ("pair", Some("value")) => new("key"),
        ("assignment_expression", Some("right")) => new("left"),
        ("export_statement", Some("value")) => new("name"),
        ("parenthesized_expression" | "as_expression" | "satisfies_expression", _) => {
            around.named_by
        }
        ("call_expression", Some("arguments")) => around
            .named_by
            .filter(|by| !by.in_call && by.whole.kind() != "pair")
            .map(|by| NamedBy {
                in_call: true,
                ..by
            }),
        ("arguments", _) if first => around.named_by.filter(|by| by.in_call),
        _ => None,
    }
}

/// What `Func::uses` has for a function that calls this name.
pub fn name_use(name: &str) -> u64 {
    hash(0, name)
}

fn hash(kind: u8, text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    (kind, text).hash(&mut hasher);
    hasher.finish()
}

/// `#[test]`, `#[tokio::test]`, `#[rstest]` and `#[cfg(test)]`
fn marks_test(attribute: &str) -> bool {
    let inner = attribute.trim_start_matches(['#', '[', ' ']);
    let end = inner.find(['(', ']', '=', ' ']).unwrap_or(inner.len());
    let (name, rest) = inner.split_at(end);
    let mut words = rest.split(|c: char| !c.is_alphanumeric() && c != '_');
    let for_tests = name == "cfg" && words.any(|w| w == "test") && !rest.contains("not(test");
    name.ends_with("test") || for_tests
}

/// A string without code inside.
fn is_string(node: Node) -> bool {
    let string = matches!(
        node.kind(),
        "string" | "string_literal" | "raw_string_literal"
    );
    let mut cursor = node.walk();
    string
        && node
            .children(&mut cursor)
            .all(|c| c.kind() != "interpolation")
}

fn short(digest: impl AsRef<[u8]>) -> Hash {
    digest.as_ref()[..16].try_into().unwrap()
}

fn docstring(body: Node) -> Option<Node> {
    let first = body.named_child(0)?;
    let is_doc = body.kind() == "block"
        && first.kind() == "expression_statement"
        && first.named_child_count() == 1
        && first.named_child(0)?.kind() == "string";
    is_doc.then_some(first)
}

/// `fmt::Display` and `Display` are the same trait, and so are `From<A>` and `From<B>`.
fn short_name(path: &str) -> &str {
    let path = path.split('<').next().unwrap_or(path).trim();
    path.rsplit("::").next().unwrap_or(path)
}

/// True when the body is empty, or a single statement that computes nothing itself.
fn is_stub(body: Node, docstring: Option<Node>) -> bool {
    let block = matches!(body.kind(), "block" | "statement_block");
    let mut cursor = body.walk();
    let parts: Vec<_> = if block {
        body.named_children(&mut cursor)
            .filter(|n| !n.kind().contains("comment") && Some(*n) != docstring)
            .collect()
    } else {
        vec![body]
    };
    match parts.as_slice() {
        [] => true,
        [one] => {
            matches!(one.kind(), "raise_statement" | "throw_statement")
                || !does_something(*one)
                || passes_on(*one)
        }
        _ => false,
    }
}

/// `return g(a, b)`: one call that gets nothing but names. There is nothing in it to share.
/// `Ok(())` is the same to the parser.
fn passes_on(statement: Node) -> bool {
    let mut node = statement;
    while matches!(
        node.kind(),
        "expression_statement"
            | "return_statement"
            | "return_expression"
            | "await"
            | "await_expression"
            | "try_expression"
    ) {
        let Some(inner) = node.named_child(0) else {
            return false;
        };
        node = inner;
    }
    if !matches!(node.kind(), "call" | "call_expression") {
        return false;
    }
    let (Some(callee), Some(arguments)) = (
        node.child_by_field_name("function"),
        node.child_by_field_name("arguments"),
    ) else {
        return false;
    };
    let mut cursor = arguments.walk();
    !does_something(callee)
        && matches!(arguments.kind(), "arguments" | "argument_list")
        && arguments
            .named_children(&mut cursor)
            .all(|a| matches!(a.kind(), "identifier" | "self" | "this" | "unit_expression"))
}

fn does_something(node: Node) -> bool {
    let mut stack = vec![node];
    while let Some(node) = stack.pop() {
        if is_work(node.kind()) {
            return true;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    false
}

fn is_work(kind: &str) -> bool {
    kind.contains("call")
        || kind.contains("binary")
        || kind.contains("comparison")
        || kind.contains("boolean_operator")
        || kind.contains("comprehension")
        || kind.contains("assignment")
        || kind.contains("template_substitution")
        || matches!(
            kind,
            "interpolation"
                | "macro_invocation"
                | "conditional_expression"
                | "ternary_expression"
                | "if_statement"
                | "if_expression"
                | "match_expression"
                | "for_statement"
                | "for_in_statement"
                | "switch_statement"
                | "match_statement"
                | "while_statement"
                | "try_statement"
                | "with_statement"
                | "new_expression"
        )
}

/// The source of a node without the indentation its first line has.
fn dedent(src: &str, node: Node) -> String {
    dedent_range(src, node.start_byte(), node.end_byte())
}

fn dedent_range(src: &str, start: usize, end: usize) -> String {
    let line_start = src[..start].rfind('\n').map_or(0, |i| i + 1);
    let indent: String = src[line_start..start]
        .chars()
        .take_while(|c| c.is_whitespace())
        .collect();
    let code = &src[start..end];
    if indent.is_empty() {
        return code.to_string();
    }
    let lines: Vec<_> = code
        .split('\n')
        .map(|l| l.strip_prefix(indent.as_str()).unwrap_or(l))
        .collect();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(path: &str, src: &str) -> Vec<String> {
        let mut funcs = parse(path, src);
        funcs.sort_by_key(|f| f.line);
        funcs
            .iter()
            .map(|f| format!("{}:{}", f.name, f.line))
            .collect()
    }

    fn one(path: &str, src: &str) -> Func {
        let mut funcs = parse(path, src);
        assert_eq!(funcs.len(), 1, "{funcs:?}");
        funcs.pop().unwrap()
    }

    #[test]
    fn python() {
        let src = "\
class Store:
    @property
    def size(self):
        return self.a + 1

async def load(x):
    def inner():
        return x + 1
    return inner
";
        assert_eq!(names("a.py", src), ["size:3", "load:6", "inner:7"]);
        let funcs = parse("a.py", src);
        assert_eq!(
            funcs.iter().find(|f| f.name == "size").unwrap().owner,
            "Store"
        );
        assert_eq!(funcs.iter().find(|f| f.name == "inner").unwrap().owner, "");
    }

    #[test]
    fn javascript_forms() {
        let src = "\
export const a = (x) => x + 1
function b() { return a(1) }
const c = computed(() => b() + 1)
class K { m() { return 1 + 1 }
  f = () => this.m() }
module.exports.d = function () { return b() }
const o = { e: () => b(), g() { return b() } }
items.map((x) => x + 1)
const h = run(1, () => b())
export default function () { return b() }
";
        let expected = [
            "a:1",
            "b:2",
            "c:3",
            "m:4",
            "f:5",
            "module.exports.d:6",
            "e:7",
            "g:7",
            "default:10",
        ];
        assert_eq!(names("a.js", src), expected);
        assert_eq!(names("a.ts", src), expected);
        assert_eq!(names("a.tsx", src), expected);
    }

    #[test]
    fn rust_tests_are_marked() {
        let src = "\
impl Repo { fn a(&self) -> u8 { self.b + 1 } }
trait T { fn sig(&self); }
#[test]
fn t() { a() }
fn plain() { a() }
#[cfg(test)]
mod tests { fn helper() { a() } }
#[cfg(not(test))]
fn real() { a() }
#[doc = \"the latest\"]
fn documented() { a() }
#[tokio::test]
async fn t2() { a() }
";
        let funcs = parse("a.rs", src);
        let tests: Vec<_> = funcs
            .iter()
            .filter(|f| f.test)
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(tests, ["t", "helper", "t2"]);
        assert_eq!(
            names("a.rs", src),
            [
                "a:1",
                "t:4",
                "plain:5",
                "helper:7",
                "real:9",
                "documented:11",
                "t2:13"
            ]
        );
        assert_eq!(funcs.iter().find(|f| f.name == "a").unwrap().owner, "Repo");
    }

    #[test]
    fn trait_methods_know_their_trait() {
        let src = "\
impl Repo { fn a(&self) { fn inner() { b() } } }
impl fmt::Display for Repo { fn fmt(&self) { fn inner() { b() } } }
impl<T> From<Vec<T>> for Repo { fn from(a: Vec<T>) -> Self { b() } }
trait Named { fn name(&self) { b() } }
";
        let funcs = parse("a.rs", src);
        let mut traits: Vec<_> = funcs
            .iter()
            .map(|f| (f.name.as_str(), f.implements.as_str()))
            .collect();
        let mut expected = [
            ("a", ""),
            ("inner", ""),
            ("fmt", "Display"),
            ("inner", ""),
            ("from", "From"),
            ("name", ""),
        ];
        traits.sort_unstable();
        expected.sort_unstable();
        assert_eq!(traits, expected);
    }

    #[test]
    fn vue_scripts_keep_their_line_numbers() {
        let src = "\
<template>
  <p v-if=\"a > b\">{{ size(1) }}</p>
</template>

<script lang=\"ts\">
export function first(a: number): number { return a + 1 }
</script>
<script setup lang=\"ts\" generic=\"T extends Record<string, string>\">
const size = (bytes: number): string => {
  return `${bytes + 1} B`
}
</script>
<style>p { color: red }</style>
";
        assert_eq!(names("a.vue", src), ["first:6", "size:9"]);
        assert!(names("a.vue", "<template><p/></template>").is_empty());
        assert!(
            names(
                "a.vue",
                "<script src=\"./x.js\" />\n<script>\nfunction f() { g() }"
            )
            .is_empty()
        );
    }

    #[test]
    fn body_ignores_name_comments_and_layout() {
        let a = one(
            "a.py",
            "def f(x):\n    \"\"\"Doc.\"\"\"\n    # why\n    return x + 1\n",
        );
        assert_eq!(a.tokens, 10);
        let c = one("a.py", "def g(x):\n    return x + 1\n");
        let d = one("a.py", "def g(x):\n    return x + 2\n");
        assert_eq!(a.body, c.body);
        assert_ne!(c.body, d.body);
        assert_ne!(a.key, c.key);
    }

    #[test]
    fn stubs() {
        for src in [
            "def f(self):\n    pass\n",
            "def f(self):\n    \"\"\"Doc.\"\"\"\n",
            "def f(self):\n    raise NotImplementedError('x')\n",
            "def f(self):\n    return self.name\n",
        ] {
            assert!(one("a.py", src).stub, "{src}");
        }
        for (path, src) in [
            ("a.py", "def f(a):\n    return g(a)\n"),
            ("a.py", "async def f(self, a):\n    await self.b.g(a)\n"),
            ("a.ts", "const f = async (a) => await g(a)"),
            ("a.rs", "async fn f(a: A) -> R { x::g(a).await }"),
            ("a.rs", "fn f(a: A) -> R { return g(a)?; }"),
            ("a.rs", "fn f(a: A) -> R { Ok(()) }"),
        ] {
            assert!(one(path, src).stub, "{src}");
        }
        for (path, src) in [
            ("a.py", "def f(a):\n    return g(a, 'b')\n"),
            ("a.py", "def f(a):\n    return g(h(a))\n"),
            ("a.py", "def f(a):\n    return h(a).g(a)\n"),
            ("a.ts", "const f = (a) => a.map((b) => b + 1)"),
            ("a.rs", "fn f(a: A) -> R { g(a.b) }"),
            ("a.rs", "fn f(a: A) -> R { h(a); g(a) }"),
        ] {
            assert!(!one(path, src).stub, "{src}");
        }
        assert!(
            !one(
                "a.ts",
                "function f(k) { switch (k) { case 1: return 'a'; default: return 'b' } }"
            )
            .stub
        );
        assert!(one("a.ts", "const f = () => {}").stub);
        assert!(one("a.ts", "const f = () => name").stub);
        assert!(!one("a.ts", "const f = (n) => `${n} B`").stub);
        assert!(!one("a.rs", "fn f(a: u8) -> u8 { a + 1 }").stub);
    }

    #[test]
    fn intended_copies() {
        let above =
            "// wehavethat: intended\nexport const f = (a) => g(a)\nconst h = (a) => g(a)\n";
        let funcs = parse("a.js", above);
        let marked: Vec<_> = funcs
            .iter()
            .filter(|f| f.intended)
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(marked, ["f"]);
        assert!(
            one(
                "a.py",
                "def f(a):\n    # wehavethat: intended\n    return g(a)\n"
            )
            .intended
        );
        assert!(
            one(
                "a.py",
                "# wehavethat: intended\n@cache\ndef f(a):\n    return g(a)\n"
            )
            .intended
        );
        assert!(
            one(
                "a.rs",
                "// wehavethat: intended\n#[inline]\nfn f(a: u8) { g(a) }"
            )
            .intended
        );
    }

    #[test]
    fn uses_leave_out_own_variables() {
        let same = |path: &str, a: &str, b: &str| one(path, a).uses == one(path, b).uses;
        assert!(same(
            "a.py",
            "def f(path, *, limit=5):\n    with open(path) as file:\n        return [json.loads(x) for x in file]\n",
            "def g(source):\n    with open(source) as handle:\n        rows = [json.loads(line) for line in handle]\n        return rows\n",
        ));
        assert!(same(
            "a.ts",
            "const f = (a: number) => { const { b, c: d } = run(a); return b + d }",
            "function g(n: string) { const { b, c: other } = run(n); return b + other }",
        ));
        assert!(same(
            "a.rs",
            "fn f(a: &str) -> usize { let n = a.len(); std::cmp::max(n, 7) }",
            "fn g(text: &str) -> usize { let size = text.len(); std::cmp::max(size, 7) }",
        ));
        // Other people's variables and what is written out do count.
        assert!(!same(
            "a.ts",
            "const f = () => { open.value = go() }",
            "const f = () => { shut.value = go() }"
        ));
        assert!(!same(
            "a.py",
            "def f():\n    return get('a')\n",
            "def f():\n    return get('b')\n"
        ));
        assert!(!same(
            "a.py",
            "def f(self):\n    return self.a()\n",
            "def f(self):\n    return self.b()\n"
        ));
    }

    #[test]
    fn changes_to_outside_variables() {
        let count = |path: &str, src: &str| one(path, src).changes.len();
        assert_eq!(
            count(
                "a.ts",
                "const f = () => { open.value = true; n += 1; m++; list[0] = 1 }"
            ),
            4
        );
        assert_eq!(
            count(
                "a.ts",
                "const f = (a) => { let b = 1; b = 2; a.c = g(b); this.d = 1 }"
            ),
            0
        );
        assert_eq!(
            count(
                "a.py",
                "def f(self, a):\n    b = g(a)\n    self.b = b\n    a[0] = b\n"
            ),
            0
        );
        assert_eq!(count("a.py", "def f(a):\n    CACHE[a] = g(a)\n"), 1);
        assert_eq!(
            count(
                "a.rs",
                "fn f(&mut self) { let mut a = 1; a += 1; self.b = a; }"
            ),
            0
        );
    }

    #[test]
    fn pieces_of_a_function() {
        let func = one(
            "a.py",
            "\n\ndef f(path, out):\n    h = sha256()\n    with open(path) as file:\n        h.update(file.read())\n    save(out, h.hexdigest(), 'done')\n    tell(out)\n",
        );
        let pieces = pieces(&func, 15);
        let lines: Vec<_> = pieces.iter().map(|p| (p.line, p.end)).collect();
        assert!(lines.contains(&(4, 6)), "{lines:?}");
        // One token of it is too little, and the whole function is no part.
        assert!(!lines.contains(&(4, 4)), "{lines:?}");
        assert!(lines.iter().all(|l| l.0 > 3), "{lines:?}");
        let hash = pieces.iter().find(|p| (p.line, p.end) == (4, 6)).unwrap();
        let alone = one(
            "b.py",
            "def g(name):\n    d = sha256()\n    with open(name) as f:\n        d.update(f.read())\n",
        );
        assert_eq!(hash.uses, alone.uses);
        assert!(hash.code.starts_with("h = sha256()\nwith open"));
    }

    #[test]
    fn pieces_of_methods_and_closures() {
        for (path, src) in [
            (
                "a.ts",
                "class A {\n  private f(a: string): B {\n    const b = go(a, 1);\n    return b.c(2);\n  }\n}",
            ),
            (
                "a.vue",
                "<script setup>\nconst f = computed(() => {\n  const b = go(a, 1);\n  return b.c(2);\n})\n</script>",
            ),
            (
                "a.rs",
                "impl A {\n    fn f(&self) -> B {\n        let b = go(self, 1);\n        b.c(2)\n    }\n}",
            ),
        ] {
            let func = one(path, src);
            let pieces = pieces(&func, 5);
            assert!(pieces.iter().any(|p| (p.line, p.end) == (3, 3)), "{path}");
        }
    }

    #[test]
    fn code_is_dedented() {
        let f = &parse(
            "a.py",
            "class A:\n    def f(self):\n        return g(\n            1)\n",
        )[0];
        assert_eq!(f.code, "def f(self):\n    return g(\n        1)");
        assert_eq!((f.line, f.end), (2, 4));
    }

    #[test]
    fn test_paths() {
        for path in [
            "tests/a.py",
            "src/test_a.py",
            "ui/a.test.ts",
            "a/__tests__/b.js",
            "conftest.py",
            "app/tests.py",
            "src/tests.rs",
        ] {
            assert!(is_test_path(path), "{path}");
        }
        for path in [
            "src/latest.py",
            "src/contest.ts",
            "testing/a.py",
            "src/attest.rs",
        ] {
            assert!(!is_test_path(path), "{path}");
        }
    }

    #[test]
    fn deep_nesting_does_not_overflow() {
        let src = format!(
            "function f() {{ return {}1{} }}",
            "[".repeat(20_000),
            "]".repeat(20_000)
        );
        parse("a.js", &src);
    }
}
