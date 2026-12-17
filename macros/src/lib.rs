use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as Tokens};
use quote::{format_ident, quote};
use syn::{
    Attribute, Block, Expr, FnArg, ItemFn, Meta, Pat, ReturnType, Stmt, Token, Type,
    ext::IdentExt,
    parse::Parser,
    parse_macro_input, parse_quote,
    punctuated::Punctuated,
    visit_mut::{self, VisitMut},
};

/// Drive localside declarations for the lifetime of their enclosing async body.
#[proc_macro_attribute]
pub fn scope(args: TokenStream, input: TokenStream) -> TokenStream {
    if !args.is_empty() {
        return syn::Error::new(Span::call_site(), "scope takes no arguments")
            .into_compile_error()
            .into();
    }
    expand(parse_macro_input!(input as ItemFn), None)
}

/// A platform entry point. Supply a driver, or enable `host` to use the macOS
/// wake/wait driver without an argument.
#[proc_macro_attribute]
pub fn main(args: TokenStream, input: TokenStream) -> TokenStream {
    let entry = if args.is_empty() {
        Entry::Host
    } else {
        Entry::Driver(parse_macro_input!(args as Expr))
    };
    expand(parse_macro_input!(input as ItemFn), Some(entry))
}

enum Entry {
    Driver(Expr),
    Host,
}

fn expand(mut function: ItemFn, entry: Option<Entry>) -> TokenStream {
    if function.sig.asyncness.is_none() {
        return syn::Error::new_spanned(&function.sig, "a scope must be async")
            .into_compile_error()
            .into();
    }
    let output: Type = match &function.sig.output {
        ReturnType::Type(_, ty) => (**ty).clone(),
        ReturnType::Default => parse_quote!(()),
    };
    let unit_entry =
        entry.is_some() && matches!(&output, Type::Tuple(tuple) if tuple.elems.is_empty());
    let error = if unit_entry {
        UnitReturns.visit_block_mut(&mut function.block);
        let returns = matches!(
            function.block.stmts.last(),
            Some(Stmt::Expr(Expr::Return(_), _))
        );
        if !returns && let Some(Stmt::Expr(tail, None)) = function.block.stmts.last_mut() {
            let value = tail.clone();
            *function.block.stmts.last_mut().expect("unit tail") =
                parse_quote!(let (): () = #value;);
        }
        if !returns {
            function.block.stmts.push(Stmt::Expr(
                parse_quote!(::core::result::Result::Ok::<(), ::core::convert::Infallible>(())),
                None,
            ));
        }
        quote!(::core::convert::Infallible)
    } else {
        quote!(<#output as ::hibana_runtime::__private::Outcome>::Error)
    };
    let mut lower = Lower {
        error,
        diagnostics: Tokens::new(),
        next: 0,
    };
    lower.body(&mut function.block);
    if !lower.diagnostics.is_empty() {
        return lower.diagnostics.into();
    }
    if let Some(entry) = entry {
        function.sig.asyncness = None;
        let body = function.block;
        function.block = Box::new(match entry {
            Entry::Driver(driver) => parse_quote!({
                ::hibana_runtime::__private::block_on(
                    ::core::pin::pin!(async move #body), #driver
                )
            }),
            Entry::Host => parse_quote!({
                ::hibana_runtime::__private::host_block_on(::core::pin::pin!(async move #body))
            }),
        });
        if unit_entry {
            let body = function.block;
            function.block = Box::new(parse_quote!({
                match #body {
                    ::core::result::Result::Ok(()) => (),
                    ::core::result::Result::Err(error) => match error {},
                }
            }));
        }
    } else {
        // Ordinary Rust 2024 function signatures support lifetime elision in
        // paths such as Endpoint<CLIENT>. Return-position impl Future captures
        // those input lifetimes without exposing a placeholder in user code.
        // Bind patterns inside the future and retain even unused arguments,
        // preserving async fn's lazy destructuring and argument ownership.
        let bindings: Vec<_> = function
            .sig
            .inputs
            .iter_mut()
            .enumerate()
            .map(|(index, argument)| match argument {
                FnArg::Typed(argument) => {
                    let pattern = argument.pat.clone();
                    let name = match argument.pat.as_mut() {
                        syn::Pat::Ident(pattern)
                            if pattern.by_ref.is_none() && pattern.subpat.is_none() =>
                        {
                            pattern.mutability = None;
                            pattern.ident.clone()
                        }
                        _ => {
                            let name = format_ident!(
                                "__hibana_argument{index}",
                                span = Span::mixed_site()
                            );
                            *argument.pat = parse_quote!(#name);
                            name
                        }
                    };
                    let attrs = &argument.attrs;
                    quote!(
                        #(#attrs)* let _ = &#name;
                        #(#attrs)* let #pattern = #name;
                    )
                }
                FnArg::Receiver(_) => quote!(let _ = &self;),
            })
            .collect();
        function.sig.asyncness = None;
        function.sig.output = parse_quote!(-> impl ::core::future::Future<Output = #output>);
        let body = function.block;
        function.block = Box::new(parse_quote!({
            async move { #(#bindings)* #body }
        }));
    }
    quote!(#function).into()
}

// A unit entry point keeps Rust's unit return contract. Only its outer body is
// adapted to the scheduler's infallible outcome; nested futures retain theirs.
struct UnitReturns;

impl VisitMut for UnitReturns {
    fn visit_expr_return_mut(&mut self, returned: &mut syn::ExprReturn) {
        let mut value = returned.expr.take();
        if let Some(value) = value.as_mut() {
            self.visit_expr_mut(value);
        }
        returned.expr = Some(Box::new(parse_quote!({
            let (): () = (#value);
            ::core::result::Result::Ok::<(), ::core::convert::Infallible>(())
        })));
    }
    fn visit_expr_async_mut(&mut self, _: &mut syn::ExprAsync) {}
    fn visit_expr_closure_mut(&mut self, _: &mut syn::ExprClosure) {}
    fn visit_item_mut(&mut self, _: &mut syn::Item) {}
}

struct Lower {
    error: Tokens,
    diagnostics: Tokens,
    next: usize,
}

fn array_child(statement: &Stmt) -> Option<&syn::ExprForLoop> {
    let Stmt::Expr(Expr::ForLoop(array), _) = statement else {
        return None;
    };
    matches!(
        array.body.stmts.as_slice(),
        [Stmt::Expr(Expr::Async(_), Some(_))]
    )
    .then_some(array)
}

fn declaration(statement: &Stmt) -> bool {
    matches!(statement, Stmt::Expr(Expr::Async(_), Some(_))) || array_child(statement).is_some()
}

// Only presence conditions belong on generated output slots. Other attributes
// remain on the source child's expression, including attributes inside cfg_attr.
fn configuration(meta: &Meta) -> syn::Result<Option<Meta>> {
    if meta.path().is_ident("cfg") {
        return Ok(Some(meta.clone()));
    }
    if !meta.path().is_ident("cfg_attr") {
        return Ok(None);
    }
    let list = meta.require_list()?;
    let arguments = Punctuated::<Meta, Token![,]>::parse_terminated.parse2(list.tokens.clone())?;
    if arguments.len() < 2 {
        return Err(syn::Error::new_spanned(
            meta,
            "cfg_attr requires a condition and attributes",
        ));
    }
    let mut arguments = arguments.into_iter();
    let condition = arguments.next().expect("checked cfg_attr condition");
    let mut attributes = Vec::new();
    for argument in arguments {
        if let Some(attribute) = configuration(&argument)? {
            attributes.push(attribute);
        }
    }
    Ok((!attributes.is_empty()).then(|| parse_quote!(cfg_attr(#condition, #(#attributes),*))))
}

// Awaiting an owned future variable transfers exactly that future. Retaining
// both its async capture and a second await slot would duplicate its buffer.
// Calls and other expressions stay lazy inside their async body.
fn forwarded(block: &Block) -> Option<&Expr> {
    let [Stmt::Expr(Expr::Await(awaited), None)] = block.stmts.as_slice() else {
        return None;
    };
    matches!(awaited.base.as_ref(), Expr::Path(_)).then_some(&awaited.base)
}

fn async_body(expression: &Expr) -> Option<&syn::ExprAsync> {
    match expression {
        Expr::Async(body) => Some(body),
        Expr::Paren(paren) if paren.attrs.is_empty() => async_body(&paren.expr),
        Expr::Group(group) if group.attrs.is_empty() => async_body(&group.expr),
        _ => None,
    }
}

// A named future may need stable storage while ordinary mutable-borrow awaits
// are cancelled and retried. Only those uses and an unambiguous explicit drop
// are eligible. Owned moves, forget, opaque macros and moving captures keep
// their ordinary Rust form; hiding an owner behind a borrowing facade there
// would change destruction or leak behavior.
struct BorrowedFutureUses<'a> {
    name: &'a syn::Ident,
    allowed: bool,
    borrowed: bool,
    async_depth: usize,
}

fn without_group(expression: &Expr) -> &Expr {
    match expression {
        Expr::Paren(paren) if paren.attrs.is_empty() => without_group(&paren.expr),
        Expr::Group(group) if group.attrs.is_empty() => without_group(&group.expr),
        _ => expression,
    }
}

fn exact_name(expression: &Expr, name: &syn::Ident) -> bool {
    matches!(without_group(expression), Expr::Path(path)
        if path.attrs.is_empty() && path.qself.is_none()
            && path.path.get_ident().is_some_and(|ident| ident.unraw() == name.unraw()))
}

fn canonical_drop(expression: &Expr, name: &syn::Ident) -> bool {
    let Expr::Call(call) = expression else {
        return false;
    };
    let Expr::Path(path) = call.func.as_ref() else {
        return false;
    };
    call.attrs.is_empty()
        && path.attrs.is_empty()
        && path.qself.is_none()
        && path.path.leading_colon.is_some()
        && path
            .path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .eq(["core", "mem", "drop"])
        && path
            .path
            .segments
            .iter()
            .all(|segment| matches!(segment.arguments, syn::PathArguments::None))
        && call.args.len() == 1
        && exact_name(&call.args[0], name)
}

struct RetainedReleases<'a> {
    name: &'a syn::Ident,
}

impl VisitMut for RetainedReleases<'_> {
    fn visit_expr_mut(&mut self, expression: &mut Expr) {
        if canonical_drop(expression, self.name) {
            // This spelling is recognized release syntax, not a promise about
            // the caller's resolution of the identifier `core`. The inherent
            // method belongs to the exact generated owner and always consumes it.
            let name = self.name;
            *expression = parse_quote!(#name.__release_at_cut());
        } else {
            visit_mut::visit_expr_mut(self, expression);
        }
    }
}

impl BorrowedFutureUses<'_> {
    fn mentions(&self, tokens: Tokens) -> bool {
        mentions(tokens, &[self.name.unraw().to_string()])
    }
}

impl VisitMut for BorrowedFutureUses<'_> {
    fn visit_expr_mut(&mut self, expression: &mut Expr) {
        if matches!(expression, Expr::Verbatim(_)) {
            self.allowed = false;
            return;
        }
        if let Expr::Await(awaited) = expression
            && awaited.attrs.is_empty()
            && let Expr::Reference(reference) = without_group(&awaited.base)
            && reference.attrs.is_empty()
            && reference.mutability.is_some()
            && exact_name(&reference.expr, self.name)
        {
            self.borrowed = true;
            return;
        }
        if self.async_depth == 0 && canonical_drop(expression, self.name) {
            return;
        }
        if exact_name(expression, self.name) {
            self.allowed = false;
            return;
        }
        visit_mut::visit_expr_mut(self, expression);
    }

    fn visit_expr_async_mut(&mut self, expression: &mut syn::ExprAsync) {
        if expression.capture.is_some() && self.mentions(quote!(#expression)) {
            self.allowed = false;
            return;
        }
        // Even `async { drop(owner) }` implicitly captures the owner by value.
        // Only borrow-await is admissible across this lexical async boundary.
        self.async_depth += 1;
        visit_mut::visit_expr_async_mut(self, expression);
        self.async_depth -= 1;
    }

    fn visit_expr_closure_mut(&mut self, expression: &mut syn::ExprClosure) {
        if self.mentions(quote!(#expression)) {
            self.allowed = false;
        } else {
            visit_mut::visit_expr_closure_mut(self, expression);
        }
    }

    fn visit_macro_mut(&mut self, expression: &mut syn::Macro) {
        // A procedural expansion may reference or shadow the local without
        // spelling its name in these input tokens. Never guess its expansion.
        let _ = expression;
        self.allowed = false;
    }

    fn visit_attribute_mut(&mut self, _: &mut Attribute) {
        // Attribute expansion is opaque for the same reason. The unchanged
        // Rust input remains available when no closed use set can be proved.
        self.allowed = false;
    }

    fn visit_token_stream_mut(&mut self, _: &mut Tokens) {
        // This also covers Verbatim foreign/impl/trait items and type bounds
        // whose syntax the current syn version does not interpret.
        self.allowed = false;
    }

    fn visit_pat_mut(&mut self, pattern: &mut Pat) {
        // Refuse shadowing rather than guessing which later uses it binds.
        if matches!(pattern, Pat::Verbatim(_)) || self.mentions(quote!(#pattern)) {
            self.allowed = false;
        } else {
            visit_mut::visit_pat_mut(self, pattern);
        }
    }

    fn visit_item_mut(&mut self, item: &mut syn::Item) {
        if matches!(item, syn::Item::Verbatim(_)) || self.mentions(quote!(#item)) {
            self.allowed = false;
        } else {
            visit_mut::visit_item_mut(self, item);
        }
    }

    fn visit_type_mut(&mut self, ty: &mut Type) {
        if matches!(ty, Type::Verbatim(_)) {
            self.allowed = false;
        } else {
            visit_mut::visit_type_mut(self, ty);
        }
    }
}

fn binding_names(pattern: &Pat) -> Option<Vec<String>> {
    match pattern {
        Pat::Ident(binding) if binding.by_ref.is_none() && binding.subpat.is_none() => {
            Some(vec![binding.ident.to_string()])
        }
        Pat::Tuple(tuple) => tuple
            .elems
            .iter()
            .try_fold(Vec::new(), |mut names, pattern| {
                names.extend(binding_names(pattern)?);
                Some(names)
            }),
        Pat::Slice(array) => array
            .elems
            .iter()
            .try_fold(Vec::new(), |mut names, pattern| {
                names.extend(binding_names(pattern)?);
                Some(names)
            }),
        _ => None,
    }
}

fn mentions(tokens: Tokens, names: &[String]) -> bool {
    tokens.into_iter().any(|token| match token {
        proc_macro2::TokenTree::Ident(name) => names
            .iter()
            .any(|input| name.unraw() == input.strip_prefix("r#").unwrap_or(input)),
        proc_macro2::TokenTree::Group(group) => mentions(group.stream(), names),
        _ => false,
    })
}

fn bare_error(expression: &Expr) -> bool {
    matches!(expression, Expr::Call(call) if matches!(call.func.as_ref(), Expr::Path(path)
        if path.path.segments.last().is_some_and(|part| part.ident == "Err")
        && path.path.segments.iter().all(|part| part.arguments.is_empty())))
}

/// An error-only child has no success data for its parent to infer. Supply unit
/// only when the parent discards values and every exit is an untyped Err.
fn discarded_value(block: &Block, collects: bool) -> Tokens {
    if !collects && let Some(Stmt::Expr(tail, None)) = block.stmts.last() {
        if bare_error(tail) {
            return quote!(());
        }
        if let Expr::Loop(repeated) = tail {
            let mut exits = LoopResults {
                loops: vec![repeated.label.as_ref().map(|label| label.name.clone())],
                has_value: false,
                unit_break: false,
                value_break: false,
            };
            exits.visit_block_mut(&mut repeated.body.clone());
            if !exits.has_value {
                return quote!(());
            }
        }
    }
    quote!(_)
}

struct LoopResults {
    loops: Vec<Option<syn::Lifetime>>,
    has_value: bool,
    unit_break: bool,
    value_break: bool,
}

impl VisitMut for LoopResults {
    fn visit_expr_break_mut(&mut self, expression: &mut syn::ExprBreak) {
        let target = match &expression.label {
            Some(label) => self
                .loops
                .iter()
                .rposition(|scope| scope.as_ref() == Some(label)),
            None => self.loops.len().checked_sub(1),
        };
        if target == Some(0) {
            self.has_value = true;
            if expression.expr.is_some() {
                self.value_break = true;
            } else {
                self.unit_break = true;
            }
        }
        visit_mut::visit_expr_break_mut(self, expression);
    }
    fn visit_expr_return_mut(&mut self, expression: &mut syn::ExprReturn) {
        if !expression
            .expr
            .as_ref()
            .is_some_and(|value| bare_error(value))
        {
            self.has_value = true;
        }
        visit_mut::visit_expr_return_mut(self, expression);
    }
    fn visit_expr_loop_mut(&mut self, expression: &mut syn::ExprLoop) {
        self.loops
            .push(expression.label.as_ref().map(|label| label.name.clone()));
        visit_mut::visit_expr_loop_mut(self, expression);
        self.loops.pop();
    }
    fn visit_expr_for_loop_mut(&mut self, expression: &mut syn::ExprForLoop) {
        self.loops
            .push(expression.label.as_ref().map(|label| label.name.clone()));
        visit_mut::visit_expr_for_loop_mut(self, expression);
        self.loops.pop();
    }
    fn visit_expr_while_mut(&mut self, expression: &mut syn::ExprWhile) {
        self.loops
            .push(expression.label.as_ref().map(|label| label.name.clone()));
        visit_mut::visit_expr_while_mut(self, expression);
        self.loops.pop();
    }
    fn visit_expr_async_mut(&mut self, _: &mut syn::ExprAsync) {}
    fn visit_expr_closure_mut(&mut self, _: &mut syn::ExprClosure) {}
    fn visit_item_mut(&mut self, _: &mut syn::Item) {}
}

fn storage(children: &[Tokens]) -> Tokens {
    match children.len() {
        0 => quote!(()),
        1 => children[0].clone(),
        count => {
            let middle = count / 2;
            let left = storage(&children[..middle]);
            let right = storage(&children[middle..]);
            quote!(::hibana_runtime::__private::Pair { left: #left, right: #right })
        }
    }
}

/// Only returns in this async body belong to its parent. Nested futures and
/// closures retain their own return boundary.
struct ParentReturns(syn::Lifetime);

impl VisitMut for ParentReturns {
    fn visit_expr_mut(&mut self, expression: &mut Expr) {
        if let Expr::Return(returned) = expression {
            let label = &self.0;
            let value = returned.expr.as_ref().map(|value| quote!(#value));
            *expression = parse_quote!(break #label (#value).map(::core::option::Option::Some));
        } else {
            visit_mut::visit_expr_mut(self, expression);
        }
    }

    fn visit_expr_async_mut(&mut self, _: &mut syn::ExprAsync) {}
    fn visit_expr_closure_mut(&mut self, _: &mut syn::ExprClosure) {}
    fn visit_item_mut(&mut self, _: &mut syn::Item) {}
}

struct ImmediateBody<'a> {
    label: syn::Lifetime,
    error: &'a Tokens,
}

impl VisitMut for ImmediateBody<'_> {
    fn visit_expr_mut(&mut self, expression: &mut Expr) {
        let label = self.label.clone();
        match expression {
            Expr::Return(returned) => {
                let value = returned.expr.as_ref();
                *expression = parse_quote!(break #label (#value));
            }
            Expr::Try(tried) => {
                self.visit_expr_mut(&mut tried.expr);
                let value = &tried.expr;
                let error = self.error;
                *expression = parse_quote!(match (#value).map_err(<#error>::from) {
                    ::core::result::Result::Ok(value) => value,
                    failure @ ::core::result::Result::Err(_) => break #label
                        failure.map(|_| unreachable!("matched an error result")),
                });
            }
            _ => visit_mut::visit_expr_mut(self, expression),
        }
    }
    fn visit_expr_async_mut(&mut self, _: &mut syn::ExprAsync) {}
    fn visit_expr_closure_mut(&mut self, _: &mut syn::ExprClosure) {}
    fn visit_item_mut(&mut self, _: &mut syn::Item) {}
}

impl Lower {
    fn retain_borrowed_futures(&mut self, block: &mut Block) {
        let mut index = 0;
        while index < block.stmts.len() {
            let candidate = match &block.stmts[index] {
                Stmt::Local(local) if local.attrs.is_empty() => match (&local.pat, &local.init) {
                    (Pat::Ident(binding), Some(initializer))
                        if binding.attrs.is_empty()
                            && binding.by_ref.is_none()
                            && binding.mutability.is_some()
                            && binding.subpat.is_none()
                            && initializer.diverge.is_none()
                            && async_body(&initializer.expr)
                                .is_some_and(|body| body.attrs.is_empty()) =>
                    {
                        Some((binding.ident.clone(), initializer.expr.clone()))
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some((name, mut future)) = candidate {
                let mut uses = BorrowedFutureUses {
                    name: &name,
                    allowed: true,
                    borrowed: false,
                    async_depth: 0,
                };
                for statement in &block.stmts[index + 1..] {
                    uses.visit_stmt_mut(&mut statement.clone());
                }
                if uses.allowed && uses.borrowed {
                    for statement in &mut block.stmts[index + 1..] {
                        RetainedReleases { name: &name }.visit_stmt_mut(statement);
                    }
                    // pin!'s token body is opaque to the later AST traversal.
                    // Lower this original async initializer exactly once now,
                    // before putting it in that final backing initializer.
                    self.visit_expr_mut(&mut future);
                    let storage = self.name("named_future");
                    block.stmts.splice(
                        index..=index,
                        [
                            parse_quote!(let #storage = ::core::pin::pin!(
                            ::hibana_runtime::__private::stored(#future)
                        );),
                            // The closed use analysis above excludes forgetting,
                            // escaping or moving this owner. Its Drop therefore
                            // precedes reclamation of the earlier pinned backing,
                            // including early return, cancellation and unwinding.
                            parse_quote!(
                                #[allow(unsafe_code)]
                                let mut #name = unsafe {
                                    ::hibana_runtime::__private::retained(#storage)
                                };
                            ),
                        ],
                    );
                    index += 1;
                }
            }
            index += 1;
        }
    }

    fn configuration(&mut self, attributes: &[Attribute]) -> Vec<Attribute> {
        attributes
            .iter()
            .filter_map(|attribute| match configuration(&attribute.meta) {
                Ok(Some(meta)) => Some(parse_quote!(#[#meta])),
                Ok(None) => None,
                Err(error) => {
                    self.diagnostics.extend(error.into_compile_error());
                    None
                }
            })
            .collect()
    }

    fn name(&mut self, purpose: &str) -> syn::Ident {
        let name = format_ident!(
            "__hibana_{}{}",
            purpose,
            self.next,
            span = Span::mixed_site()
        );
        self.next += 1;
        name
    }

    fn placed(&mut self, attrs: &[Attribute], future: Tokens, placements: &mut Tokens) -> Tokens {
        let configuration = self.configuration(attrs);
        let name = self.name("future");
        placements.extend(quote!(
            #(#attrs)* let #name = ::core::pin::pin!(::core::option::Option::Some(#future));
        ));
        quote!({ #(#configuration)* {
            ::hibana_runtime::__private::Leaf {
                future: ::core::option::Option::Some(::hibana_runtime::__private::placed(#name)),
            }
        }})
    }

    fn child(&mut self, block: &mut Block) {
        // A trailing declaration returns its successful child values. A normal
        // unit-valued body keeps its ordinary success value ().
        let has_value = match block.stmts.last() {
            Some(statement) if declaration(statement) => true,
            Some(Stmt::Expr(Expr::ForLoop(_) | Expr::While(_), None)) => false,
            Some(Stmt::Expr(Expr::Loop(repeated), None)) => {
                let mut exits = LoopResults {
                    loops: vec![repeated.label.as_ref().map(|label| label.name.clone())],
                    has_value: false,
                    unit_break: false,
                    value_break: false,
                };
                exits.visit_block_mut(&mut repeated.body.clone());
                !exits.unit_break || exits.value_break
            }
            Some(Stmt::Expr(Expr::If(branch), None)) => branch.else_branch.is_some(),
            Some(Stmt::Expr(_, None)) => true,
            _ => false,
        };
        if !has_value {
            let error = &self.error;
            block.stmts.push(Stmt::Expr(
                parse_quote!(::core::result::Result::Ok::<(), #error>(())),
                None,
            ));
        }
        // A direct receive may have a narrower error type than its enclosing
        // scope. Convert the final awaited Result just as `?` would do.
        if let Some(Stmt::Expr(tail @ Expr::Await(_), None)) = block.stmts.last_mut() {
            let error = &self.error;
            *tail = parse_quote!((#tail).map_err(<#error>::from));
        }
        self.body(block);
    }

    fn body(&mut self, block: &mut Block) {
        self.retain_borrowed_futures(block);
        let collects = block.stmts.last().is_some_and(declaration);
        for statement in &mut block.stmts {
            if array_child(statement).is_some() {
                let Stmt::Expr(Expr::ForLoop(array), _) = statement else {
                    unreachable!()
                };
                if array.label.is_some() {
                    self.diagnostics.extend(
                        syn::Error::new_spanned(
                            &array.label,
                            "an array of async children has no loop control-flow label",
                        )
                        .into_compile_error(),
                    );
                }
                self.visit_expr_mut(&mut array.expr);
                let Stmt::Expr(Expr::Async(child), _) = &mut array.body.stmts[0] else {
                    unreachable!()
                };
                if forwarded(&child.block).is_none() {
                    self.child(&mut child.block);
                }
            } else if let Stmt::Expr(Expr::Async(child), Some(_)) = statement {
                if forwarded(&child.block).is_none() {
                    self.child(&mut child.block);
                }
            } else {
                visit_mut::visit_stmt_mut(self, statement);
            }
        }
        let source = core::mem::take(&mut block.stmts);
        if !collects {
            block.stmts = self.statements(source, &mut [].iter(), false);
            return;
        }

        // Outputs are ordinary unpinned data, not futures, receivers or wakers.
        // Allocate one per declaration before the parent splits into async
        // continuations; construct each future only at its source position.
        let outputs: Vec<_> = source
            .iter()
            .filter(|statement| declaration(statement))
            .map(|statement| {
                let (attrs, visible) = match statement {
                    Stmt::Expr(Expr::Async(child), _) => {
                        let attrs = self.configuration(&child.attrs);
                        (attrs.clone(), attrs)
                    }
                    Stmt::Expr(Expr::ForLoop(array), _) => {
                        let attrs = self.configuration(&array.attrs);
                        let mut visible = attrs.clone();
                        let Stmt::Expr(Expr::Async(child), _) = &array.body.stmts[0] else {
                            unreachable!("array child")
                        };
                        visible.extend(self.configuration(&child.attrs));
                        (attrs, visible)
                    }
                    _ => unreachable!(),
                };
                (self.name("value"), attrs, visible)
            })
            .collect();
        let declarations = outputs.iter().map(|(name, attrs, _)| {
            quote!(
                #(#attrs)* let mut #name = ::hibana_runtime::__private::empty_values();
            )
        });
        let values: Vec<_> = outputs
            .iter()
            .map(|(name, _, attrs)| {
                quote!(
                    #(#attrs)* ::hibana_runtime::__private::take_values(#name)
                )
            })
            .collect();
        let value = match values.as_slice() {
            [value] => quote!({ #value }),
            _ => quote!((#(#values,)*)),
        };
        let slots: Vec<_> = outputs.iter().map(|(name, _, _)| name.clone()).collect();
        let mut source = source;
        let error = &self.error;
        source.push(Stmt::Expr(
            parse_quote!(::core::result::Result::Ok::<_, #error>(::core::option::Option::None)),
            None,
        ));
        let mut remaining_outputs = slots.iter();
        let body = self.statements(source, &mut remaining_outputs, true);
        assert!(
            remaining_outputs.next().is_none(),
            "every child has one output slot"
        );
        let error = &self.error;
        block.stmts = vec![Stmt::Expr(
            parse_quote!({
                #(#declarations)*
                match { #(#body)* }? {
                    ::core::option::Option::Some(value) => ::core::result::Result::Ok::<_, #error>(value),
                    ::core::option::Option::None => ::core::result::Result::Ok::<_, #error>(#value),
                }
            }),
            None,
        )];
    }

    fn statements<'a>(
        &mut self,
        mut statements: Vec<Stmt>,
        outputs: &mut impl Iterator<Item = &'a syn::Ident>,
        collects: bool,
    ) -> Vec<Stmt> {
        // Every parent segment has its own real async return boundary. A
        // labelled block keeps source early returns inside that segment without
        // adding an async adapter around the inputs and copying their storage.
        let label = syn::Lifetime::new(&format!("'{}", self.name("parent")), Span::mixed_site());
        let first = statements.iter().position(declaration);
        let mut remaining = first
            .map(|first| statements.split_off(first))
            .unwrap_or_default();
        if collects {
            let mut returns = ParentReturns(label.clone());
            for statement in &mut statements {
                returns.visit_stmt_mut(statement);
            }
        }
        let Some(_) = first else {
            return if collects {
                vec![Stmt::Expr(parse_quote!(#label: { #(#statements)* }), None)]
            } else {
                statements
            };
        };
        let count = remaining
            .iter()
            .take_while(|statement| declaration(statement))
            .count();
        let suffix = remaining.split_off(count);
        // When a binding only supplies owned futures to these children, end
        // its temporary storage inside the final pinned rows' initializer.
        // Other locals, borrowed inputs and parent effects keep their source
        // scope. In particular, never move an owned buffer behind its borrower.
        let fused = if collects
            && let Some(Stmt::Local(binding)) = statements.last()
            && binding.attrs.is_empty()
            && let Some(mut names) = binding_names(&binding.pat)
        {
            let inputs: Option<Vec<_>> = remaining
                .iter()
                .map(|statement| {
                    let Stmt::Expr(Expr::Async(child), _) = statement else {
                        return None;
                    };
                    if !child.attrs.is_empty() {
                        return None;
                    }
                    let Expr::Path(path) = forwarded(&child.block)? else {
                        return None;
                    };
                    path.path.get_ident().map(ToString::to_string)
                })
                .collect();
            names.sort();
            if let Some(mut inputs) = inputs {
                inputs.sort();
                if names == inputs && !mentions(quote!(#(#suffix)*), &names) {
                    statements.pop()
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let mut placements = Tokens::new();
        let mut children = Vec::new();
        let error = self.error.clone();
        for statement in remaining {
            let (attrs, future, array) = match statement {
                Stmt::Expr(Expr::Async(child), _) => {
                    let attrs = child.attrs;
                    let capture = child.capture;
                    let block = child.block;
                    let value = discarded_value(&block, collects);
                    let future = if let Some(input) = forwarded(&block) {
                        quote!(#input)
                    } else {
                        quote!(::hibana_runtime::__private::call_once(
                            async #capture || -> ::core::result::Result<#value, #error> #block
                        ))
                    };
                    (attrs, future, None)
                }
                Stmt::Expr(Expr::ForLoop(array), _) => {
                    let attrs = array.attrs;
                    let input = array.expr;
                    let pattern = array.pat;
                    let Stmt::Expr(Expr::Async(child), _) =
                        array.body.stmts.into_iter().next().expect("array child")
                    else {
                        unreachable!()
                    };
                    let child_attrs = child.attrs;
                    let block = child.block;
                    let value = discarded_value(&block, collects);
                    let future = if let Some(input) = forwarded(&block) {
                        quote!(#input)
                    } else {
                        quote!(
                            ::hibana_runtime::__private::call_once(
                                async move || -> ::core::result::Result<#value, #error> #block
                            )
                        )
                    };
                    (attrs, future, Some((input, pattern, child_attrs)))
                }
                _ => unreachable!("only async and fixed-array declarations"),
            };
            if let Some((input, pattern, child_attrs)) = array {
                let storage = self.name("array");
                let rows = self.name("array_rows");
                let configuration = self.configuration(&attrs);
                let initialize = if collects {
                    let slot = outputs.next().expect("one output slot per child");
                    quote!(::hibana_runtime::__private::input_array(
                        #storage, #input, &mut #slot,
                        |#pattern| { #(#child_attrs)* { #future } }
                    ))
                } else {
                    quote!(#storage.initialize(#input, |#pattern| {
                        #(#child_attrs)* {
                            ::hibana_runtime::__private::Leaf {
                                future: ::core::option::Option::Some(#future),
                            }
                        }
                    }))
                };
                // Materialize the empty owner in the pinned slot. A call
                // returning it by value can reserve an array-sized temporary
                // in the polling frame, even though its rows are uninitialized.
                placements.extend(quote!(
                    #(#attrs)* let #storage = ::core::pin::pin!(const {
                        ::hibana_runtime::__private::ArrayRows::empty()
                    });
                    #(#configuration)* let #rows =
                        ::hibana_runtime::__private::placed_rows::<#error, _>(#initialize);
                ));
                children.push(quote!({ #(#configuration)* { #rows } }));
            } else if collects {
                let slot = outputs.next().expect("one output slot per child");
                if fused.is_some() {
                    children
                        .push(quote!(::hibana_runtime::__private::input_rows(#future, &mut #slot)));
                    continue;
                }
                let pinned = self.name("inputs");
                let configuration = self.configuration(&attrs);
                placements.extend(quote!(
                    #(#attrs)* let #pinned = ::core::pin::pin!(
                        ::hibana_runtime::__private::input_rows(#future, &mut #slot)
                    );
                ));
                children.push(quote!({ #(#configuration)* {
                    ::hibana_runtime::__private::placed_rows::<#error, _>(#pinned)
                }}));
            } else {
                children.push(self.placed(&attrs, future, &mut placements));
            }
        }
        if let Some(binding) = fused {
            let pinned = self.name("inputs");
            let rows = storage(&children);
            placements.extend(quote!(let #pinned = ::core::pin::pin!({ #binding #rows });));
            children = vec![quote!(::hibana_runtime::__private::placed_rows::<#error, _>(#pinned))];
        }
        let tail: Expr = if suffix.is_empty() || (collects && suffix.len() == 1) {
            let rows = storage(&children);
            // Collected bodies append one generated Ok(None) after the last
            // declarations. It has no parent effect or future to drive. Keep
            // its result after completion without adding a scheduler slot.
            let completed = if collects {
                quote!(.map(|()| ::core::option::Option::None))
            } else {
                Tokens::new()
            };
            parse_quote!({
                #placements
                ::hibana_runtime::__private::Runtime::<#error, _>::new(#rows).await #completed
            })
        } else {
            let output = self.name("output");
            let suffix = Block {
                brace_token: Default::default(),
                stmts: self.statements(suffix, outputs, collects),
            };
            let parent = self.placed(&[], quote!(
                ::hibana_runtime::__private::store_result(
                    ::hibana_runtime::__private::call_once(async || -> ::core::result::Result<_, #error> #suffix),
                    &mut #output,
                )
            ), &mut placements);
            children.push(parent);
            let rows = storage(&children);
            parse_quote!({
                let mut #output = ::core::option::Option::None;
                {
                    #placements
                    ::hibana_runtime::__private::Runtime::<#error, _>::new(#rows).await?;
                }
                ::core::result::Result::Ok::<_, #error>(#output.expect("completed async body produced its value"))
            })
        };
        statements.push(Stmt::Expr(tail, None));
        if collects {
            vec![Stmt::Expr(parse_quote!(#label: { #(#statements)* }), None)]
        } else {
            statements
        }
    }
}

impl VisitMut for Lower {
    fn visit_expr_mut(&mut self, expression: &mut Expr) {
        if let Expr::Await(awaited) = expression
            && let Some(body) = async_body(&awaited.base)
            && body.capture.is_none()
            && body.block.stmts.iter().any(declaration)
        {
            // An immediately awaited scope needs a lifetime/return boundary,
            // not another future holding copies of captured input buffers.
            let mut block = body.block.clone();
            self.body(&mut block);
            let label = syn::Lifetime::new(&format!("'{}", self.name("scope")), Span::mixed_site());
            ImmediateBody {
                label: label.clone(),
                error: &self.error,
            }
            .visit_block_mut(&mut block);
            let mut result: syn::ExprBlock = parse_quote!(#label: #block);
            result.attrs = body.attrs.iter().chain(&awaited.attrs).cloned().collect();
            *expression = Expr::Block(result);
            return;
        }
        visit_mut::visit_expr_mut(self, expression);
    }
    fn visit_block_mut(&mut self, block: &mut Block) {
        for statement in &mut block.stmts {
            if declaration(statement) {
                self.diagnostics.extend(
                    syn::Error::new_spanned(
                        statement,
                        "async children belong to an async body; ordinary blocks never wait",
                    )
                    .into_compile_error(),
                );
            } else {
                visit_mut::visit_stmt_mut(self, statement);
            }
        }
    }
    fn visit_expr_async_mut(&mut self, expr: &mut syn::ExprAsync) {
        self.body(&mut expr.block);
    }
    fn visit_expr_closure_mut(&mut self, _: &mut syn::ExprClosure) {}
    fn visit_item_mut(&mut self, _: &mut syn::Item) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn retained(block: &mut Block) {
        Lower {
            error: quote!(()),
            diagnostics: Tokens::new(),
            next: 0,
        }
        .retain_borrowed_futures(block);
    }

    #[test]
    fn named_future_borrow_await_gets_one_final_slot() {
        let mut block: Block = parse_quote!({
            let mut work = async { input.await };
            let actual = (&mut work).await?;
            ::core::mem::drop(work);
            Ok(actual)
        });
        retained(&mut block);
        let text = quote!(#block).to_string();
        assert_eq!(text.matches("__private :: retained").count(), 1);
        assert_eq!(text.matches("pin !").count(), 1);
        assert!(text.contains("work . __release_at_cut ()"));
        assert!(!text.contains("core :: mem :: drop (work)"));
    }

    #[test]
    fn unsupported_named_owner_uses_keep_the_original_ast() {
        let cases: Vec<Block> = vec![
            parse_quote!({
                let mut f = async { input.await };
                (&mut f).await;
                ::core::mem::forget(f);
            }),
            parse_quote!({
                let mut r#f = async { input.await };
                (&mut r#f).await;
                ::core::mem::forget(f);
            }),
            parse_quote!({
                let mut f = async { input.await };
                (&mut f).await;
                ::core::mem::forget(r#f);
            }),
            parse_quote!({
                let mut f = async { input.await };
                (&mut f).await;
                let child = async {
                    ::core::mem::drop(f);
                };
                ::core::mem::forget(child);
            }),
            parse_quote!({
                let mut f = async { input.await };
                (&mut f).await;
                consume(f);
            }),
            parse_quote!({
                let mut f = async { input.await };
                (&mut f).await;
                drop(f);
            }),
            parse_quote!({
                let mut f = async { input.await };
                (&mut f).await;
                opaque!(f);
            }),
            parse_quote!({
                let mut f = async { input.await };
                (&mut f).await;
                opaque!();
            }),
            parse_quote!({
                let mut f = async { input.await };
                async move { (&mut f).await };
            }),
            parse_quote!({
                let mut f = async { input.await };
                (&mut f).await;
                let f = 7;
            }),
            parse_quote!({
                let mut f = async { input.await };
                (&mut f).await;
                let closure = || &mut f;
            }),
            parse_quote!({
                let mut f = async { input.await };
                (&mut f).await;
                return f;
            }),
            parse_quote!({
                let mut f = async { input.await };
                f.await;
            }),
        ];
        for mut block in cases {
            let original = quote!(#block).to_string();
            retained(&mut block);
            assert_eq!(quote!(#block).to_string(), original);
        }
    }

    #[test]
    fn fixed_array_scopes_parse_after_lowering() {
        let mut block: Block = parse_quote!({
            let values = async {
                for input in input {
                    async move { input.await };
                }
            }
            .await?;
            let nested = async {
                for row in [[1, 2], [3, 4]]
                    .map(|row| row.map(|value| core::future::ready(Ok::<_, ()>(value))))
                {
                    async move {
                        for input in row {
                            async move { input.await };
                        }
                    };
                }
            }
            .await?;
            let empty = async {
                for input in [] as [core::future::Ready<Result<u32, ()>>; 0] {
                    async move { input.await };
                }
            }
            .await?;
            Ok((values, nested, empty))
        });
        let mut lower = Lower {
            error: quote!(()),
            diagnostics: Tokens::new(),
            next: 0,
        };
        lower.body(&mut block);
        assert!(lower.diagnostics.is_empty());
        syn::parse2::<Block>(quote!(#block)).unwrap();
    }
}
