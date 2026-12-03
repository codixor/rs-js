use std::collections::{HashMap, HashSet};

use oxc::ast::ast::{
    Argument, AssignmentExpression, AssignmentTarget, BindingPattern, CallExpression, Expression,
    IdentifierReference, VariableDeclarator,
};
use oxc::semantic::{Scoping, SymbolId};
use oxc::syntax::operator::BinaryOperator;

use super::{global_name, is_function_constructor};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Kind {
    Eval,
    Compiler,
    Callable,
    GlobalObject,
    String,
}

type Fact = (SymbolId, Kind);
const TRACKED_KINDS: [Kind; 5] = [
    Kind::Eval,
    Kind::Compiler,
    Kind::Callable,
    Kind::GlobalObject,
    Kind::String,
];

#[derive(Clone, Copy, Debug)]
enum Source {
    Known(bool),
    Binding(Fact),
}

fn symbol(id: &IdentifierReference<'_>, scoping: &Scoping) -> Option<SymbolId> {
    scoping.get_reference(id.reference_id.get()?).symbol_id()
}

fn builtin(name: &str, kind: Kind) -> bool {
    match kind {
        Kind::Eval => name == "eval",
        Kind::Compiler => is_function_constructor(name),
        Kind::Callable => {
            name == "eval"
                || is_function_constructor(name)
                || matches!(
                    name,
                    "Object"
                        | "Array"
                        | "String"
                        | "Number"
                        | "Boolean"
                        | "RegExp"
                        | "Date"
                        | "Promise"
                )
        }
        Kind::GlobalObject => matches!(name, "globalThis" | "window" | "self" | "global"),
        Kind::String => false,
    }
}

// A value either establishes the requested fact directly or depends on a lexical binding.
fn source<'e, 'a>(
    mut expr: &'e Expression<'a>,
    mut kind: Kind,
    scoping: &Scoping,
    alternatives: &mut Vec<(&'e Expression<'a>, Kind)>,
) -> Source {
    loop {
        expr = expr.get_inner_expression();
        match expr {
            Expression::ConditionalExpression(choice) => {
                alternatives.push((&choice.alternate, kind));
                expr = &choice.consequent;
                continue;
            }
            Expression::LogicalExpression(choice) => {
                alternatives.push((&choice.right, kind));
                expr = &choice.left;
                continue;
            }
            Expression::BinaryExpression(add)
                if kind == Kind::String && add.operator == BinaryOperator::Addition =>
            {
                alternatives.push((&add.right, kind));
                expr = &add.left;
                continue;
            }
            Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => {
                return Source::Known(kind == Kind::String);
            }
            _ => {}
        }
        if let Expression::SequenceExpression(seq) = expr
            && let Some(last) = seq.expressions.last()
        {
            expr = last;
            continue;
        }
        if let Expression::Identifier(id) = expr {
            return match symbol(id, scoping) {
                Some(sym)
                    if kind == Kind::Callable && {
                        let flags = scoping.symbol_flags(sym);
                        flags.is_function() || flags.is_class()
                    } =>
                {
                    Source::Known(true)
                }
                Some(sym) => Source::Binding((sym, kind)),
                None => Source::Known(builtin(id.name.as_str(), kind)),
            };
        }
        if let Expression::CallExpression(call) = expr
            && let Some(method) = call.callee.get_member_expr()
            && method
                .static_property_name()
                .is_some_and(|name| name == "bind")
            && matches!(kind, Kind::Callable | Kind::Compiler | Kind::Eval)
        {
            expr = method.object();
            continue;
        }
        if let Some(member) = expr.get_member_expr()
            && let Some(name) = member
                .static_property_name()
                .and_then(oxc::str::JSStr::as_str)
        {
            // An ordinary object's constructor is callable. Its own constructor,
            // like the constructor of a function expression, can compile strings.
            if name == "constructor" {
                if kind != Kind::Compiler {
                    return Source::Known(kind == Kind::Callable);
                }
                kind = Kind::Callable;
            } else if kind == Kind::Callable && name == "prototype" {
                kind = Kind::Compiler;
            } else if builtin(name, kind) {
                kind = Kind::GlobalObject;
            } else {
                return Source::Known(false);
            }
            expr = member.object();
            continue;
        }
        return Source::Known(
            kind == Kind::Callable
                && (expr.is_function() || matches!(expr, Expression::ClassExpression(_))),
        );
    }
}

#[derive(Debug, Default)]
pub(super) struct CspCalls {
    known: HashSet<Fact>,
    dependents: HashMap<Fact, Vec<Destination>>,
    sites: Vec<(Kind, bool)>,
}

#[derive(Clone, Copy, Debug)]
enum Destination {
    Binding(Fact),
    Call(usize),
}

impl CspCalls {
    fn mark(&mut self, dest: Destination) -> Option<Fact> {
        match dest {
            Destination::Binding(fact) => self.known.insert(fact).then_some(fact),
            Destination::Call(idx) => {
                self.sites[idx].1 = true;
                None
            }
        }
    }

    fn track(&mut self, value: &Expression<'_>, kind: Kind, dest: Destination, scoping: &Scoping) {
        let mut alternatives = Vec::new();
        let mut next = Some((value, kind));
        while let Some((expr, kind)) = next {
            match source(expr, kind, scoping, &mut alternatives) {
                Source::Known(true) => {
                    self.mark(dest);
                    break;
                }
                Source::Binding(fact) => self.dependents.entry(fact).or_default().push(dest),
                Source::Known(false) => {}
            }
            next = alternatives.pop();
        }
    }

    fn alias(&mut self, dest: SymbolId, value: &Expression<'_>, scoping: &Scoping) {
        for kind in TRACKED_KINDS {
            self.track(value, kind, Destination::Binding((dest, kind)), scoping);
        }
    }

    pub(super) fn declaration(&mut self, decl: &VariableDeclarator<'_>, scoping: &Scoping) {
        let Some(init) = &decl.init else { return };
        match &decl.id {
            BindingPattern::BindingIdentifier(id) => {
                if let Some(dest) = id.symbol_id.get() {
                    self.alias(dest, init, scoping);
                }
            }
            BindingPattern::ObjectPattern(pattern) => {
                for prop in &pattern.properties {
                    if let BindingPattern::BindingIdentifier(id) = &prop.value
                        && let Some(dest) = id.symbol_id.get()
                        && let Some(name) = prop.key.static_name()
                        && let Some(name) = name.as_str()
                    {
                        for kind in TRACKED_KINDS {
                            if builtin(name, kind) {
                                self.track(
                                    init,
                                    Kind::GlobalObject,
                                    Destination::Binding((dest, kind)),
                                    scoping,
                                );
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn assignment(&mut self, node: &AssignmentExpression<'_>, scoping: &Scoping) {
        if (node.operator.is_assign() || node.operator.is_logical())
            && let AssignmentTarget::AssignmentTargetIdentifier(id) = &node.left
            && let Some(dest) = symbol(id, scoping)
        {
            self.alias(dest, &node.right, scoping);
        }
    }

    fn observe(&mut self, expr: &Expression<'_>, kind: Kind, scoping: &Scoping) {
        let site = self.sites.len();
        self.sites.push((kind, false));
        self.track(expr, kind, Destination::Call(site), scoping);
    }

    pub(super) fn construct(&mut self, callee: &Expression<'_>, scoping: &Scoping) {
        self.observe(callee, Kind::Compiler, scoping);
    }

    pub(super) fn call(&mut self, node: &CallExpression<'_>, scoping: &Scoping) {
        let mut target = node.callee.get_inner_expression();
        while let Expression::SequenceExpression(sequence) = target {
            let Some(last) = sequence.expressions.last() else {
                return;
            };
            target = last.get_inner_expression();
        }
        if matches!(
            global_name(target, scoping),
            Some("setTimeout" | "setInterval" | "setImmediate")
        ) && let Some(callback) = node.arguments.first().and_then(Argument::as_expression)
        {
            self.observe(callback, Kind::String, scoping);
            return;
        }
        if let Some(member) = target.get_member_expr() {
            let method = member
                .static_property_name()
                .and_then(oxc::str::JSStr::as_str);
            if matches!(method, Some("apply" | "construct"))
                && global_name(member.object(), scoping) == Some("Reflect")
            {
                let Some(first) = node.arguments.first().and_then(Argument::as_expression) else {
                    return;
                };
                if method == Some("construct") {
                    self.construct(first, scoping);
                    return;
                }
                target = first;
            } else if matches!(method, Some("call" | "apply")) {
                target = member.object();
            }
        }
        self.construct(target, scoping);
        self.observe(target, Kind::Eval, scoping);
    }

    pub(super) fn counts(mut self) -> (u64, u64, u64) {
        // A closure may use an alias initialized later in the file. Propagate each
        // fact once, after collecting all writes, including writes in other scopes.
        let mut pending: Vec<_> = self.known.iter().copied().collect();
        while let Some(fact) = pending.pop() {
            if let Some(destinations) = self.dependents.remove(&fact) {
                for dest in destinations {
                    if let Some(new_fact) = self.mark(dest) {
                        pending.push(new_fact);
                    }
                }
            }
        }
        let count = |kind| {
            self.sites
                .iter()
                .filter(|site| **site == (kind, true))
                .count() as u64
        };
        (
            count(Kind::Eval),
            count(Kind::Compiler),
            count(Kind::String),
        )
    }
}
