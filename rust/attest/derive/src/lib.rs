//! Derives for `attest`. Use them through `attest`, never directly: the generated code names
//! `::attest::...` and `::attest::__private`.
//!
//! The one job of this crate is that nothing can be left out by accident. A question type
//! cannot be written by hand, so there is no `encode` that forgets a field. Every field of a
//! derived struct is in the question or says, in writing, that the answer rests on it.

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as T2};
use quote::quote;
use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{parse_macro_input, Attribute, Data, DeriveInput, Error, Field, Fields, Ident, Index, LitStr, Result, Token};

/// Make a plain value type encodable: a struct or an enum. Every field is written with its name
/// and its own type's canonical encoding, under the type's module path and name (and, for an
/// enum, the variant's), so two types, two fields or two variants that hold the same bytes are
/// still different values, even when two modules each have a `Money`. A field has no attribute: a
/// set is a `BTreeSet<T>` and a map a `BTreeMap<K, V>` (a set of pairs), and the type says so.
#[proc_macro_derive(Encode, attributes(question))]
pub fn derive_encode(ts: TokenStream) -> TokenStream {
    expand_encode(parse_macro_input!(ts as DeriveInput)).unwrap_or_else(Error::into_compile_error).into()
}

/// Make a struct a question: `#[question(kind = "example.thing.v1", output = AnswerType)]` names it and the type of its
/// answer (the attestor that answers it is built for exactly that type; the id does not hold it, so if what `output` *means*
/// changes while its JSON stays the same, bump the attestor's version and the version of any table that stores it); every field is part
/// of the question, by name, unless it is marked as what the answer rests on
/// (`#[question(upstream, about = ...)]`, `#[question(state)]`). An upstream field says what its answer must
/// be about: `about` is the question (or its `QuestionId`) the question's own fields name, and a held answer
/// about anything else makes the question unaskable. A collection whose order and repeats mean nothing is
/// a `BTreeSet<T>` or a `BTreeMap<K, V>`, never a `Vec` with a flag: the value your function reads
/// is then the value the id was made from. There is no way to leave a field out, and no way
/// to swap two fields' meanings without changing the id or the basis: the names are in the id,
/// and a field the answer rests on files what it holds under its name in the basis. A question
/// whose every field is something it rests on is refused: nothing in it says what it is about.
#[proc_macro_derive(Question, attributes(question))]
pub fn derive_question(ts: TokenStream) -> TokenStream {
    expand_question(parse_macro_input!(ts as DeriveInput)).unwrap_or_else(Error::into_compile_error).into()
}

// ------------------------------------------------------------------------------------------
// shared

struct Slot<'a> {
    field: &'a Field,
    /// `self.name` or `self.0`, or the binding of a variant's field
    access: T2,
    /// What goes into the encoding as this field's name: its identifier, or its position for a
    /// tuple field.
    name: String,
}

fn fields_slots<'a>(fields: &'a Fields, binding: impl Fn(usize, Option<&Ident>) -> T2) -> Result<Vec<Slot<'a>>> {
    match fields {
        Fields::Named(n) => n
            .named
            .iter()
            .enumerate()
            .map(|(i, f)| {
                // syn gives every field of a braced body an identifier; a missing one is refused as a compile error, never guessed at.
                let id = f.ident.as_ref().ok_or_else(|| Error::new(f.span(), "a braced field with no name"))?;
                // `unraw`: a field spelled `r#type` is the field `type`, as serde reads it.
                Ok(Slot { field: f, access: binding(i, Some(id)), name: id.unraw().to_string() })
            })
            .collect(),
        Fields::Unnamed(u) => u
            .unnamed
            .iter()
            .enumerate()
            .map(|(i, f)| Ok(Slot { field: f, access: binding(i, None), name: i.to_string() }))
            .collect(),
        Fields::Unit => Ok(Vec::new()),
    }
}

/// A tuple with two or more fields identifies its fields by position only, so swapping what two
/// same-typed fields mean would keep every id. Name them.
fn refuse_positional(fields: &Fields, owner: &Ident) -> Result<()> {
    if let Fields::Unnamed(u) = fields {
        if u.unnamed.len() > 1 {
            return Err(Error::new(
                owner.span(),
                "a tuple type with two or more fields cannot be encoded: its fields have no names, so swapping what two of them mean would keep every id. Give the fields names (a single-field tuple type is fine)",
            ));
        }
    }
    Ok(())
}

fn struct_slots<'a>(input: &'a DeriveInput, what: &str) -> Result<Vec<Slot<'a>>> {
    let data = match &input.data {
        Data::Struct(s) => s,
        Data::Enum(_) | Data::Union(_) => {
            return Err(Error::new(
                input.ident.span(),
                format!("derive({what}) supports structs only: a question names its fields. (An enum can be a field of one: derive(Encode) on the enum.)"),
            ))
        }
    };
    refuse_positional(&data.fields, &input.ident)?;
    fields_slots(&data.fields, |i, id| match id {
        Some(id) => quote!(self.#id),
        None => {
            let ix = Index::from(i);
            quote!(self.#ix)
        }
    })
}

/// Why a kind label is refused, or `None`. The same three standard checks as an attestor's name (NFC, the
/// Unicode identifier profile, one script; see `attest`'s `identity.rs`), written twice because this crate
/// cannot depend on `attest`; both call the same two crates and keep no table of their own. A kind is also
/// lowercase, so "Example.Thing" and "example.thing" are not two kinds that print alike.
fn kind_problem(k: &str) -> Option<String> {
    use unicode_normalization::is_nfc;
    use unicode_security::{GeneralSecurityProfile, RestrictionLevel, RestrictionLevelDetection};
    if k.is_empty() {
        return Some("is empty".into());
    }
    if !is_nfc(k) {
        return Some("is not in Unicode normalization form NFC (the same text can be spelled two ways; write the composed one)".into());
    }
    if let Some(c) = k.chars().find(|c| c.is_uppercase()) {
        return Some(format!("has the uppercase letter {c:?}; a kind is lowercase"));
    }
    match k.detect_restriction_level() {
        RestrictionLevel::Unrestricted => {
            let c = k.chars().find(|c| !c.identifier_allowed()).unwrap_or('\u{fffd}');
            Some(format!("contains {c:?} (U+{:04X}), which an identifier cannot hold (an invisible or bidirectional control, a space, a symbol; letters, digits and . _ - : are fine)", c as u32))
        }
        l if l <= RestrictionLevel::SingleScript => None,
        _ => Some("mixes scripts (a letter from another alphabet that looks like a Latin one would make a second kind that prints as the first)".into()),
    }
}

// ------------------------------------------------------------------------------------------
// Encode and Question

enum Plan {
    Plain,
    /// The answer rests on this field, and the tokens say what the held answer must be about.
    Upstream(T2),
    State,
}

/// The words of `#[question(..)]` on a field. Typed keywords, so no string decides which word it was: the
/// parser peeks each one, and anything else is `Unknown` with only its span kept to point the error at.
mod kw {
    syn::custom_keyword!(about);
    syn::custom_keyword!(upstream);
    syn::custom_keyword!(state);
    syn::custom_keyword!(set);
    syn::custom_keyword!(kind);
    syn::custom_keyword!(output);
}

enum Word {
    Set(Span),
    Upstream(Span),
    State(Span),
    Unknown(Span),
}

/// The words of a field's `#[question(...)]`, and what follows `about =`. `about` takes the rest of the
/// attribute as raw tokens, so it is whatever expression the caller writes (a closure, a turbofish with
/// commas in it) without this crate parsing Rust expressions: the compiler checks it where it is used.
struct FieldArgs {
    words: Vec<Word>,
    about: Option<(Span, T2)>,
}

fn field_args(attr: &Attribute) -> Result<FieldArgs> {
    attr.parse_args_with(|input: syn::parse::ParseStream| {
        let mut args = FieldArgs { words: Vec::new(), about: None };
        while !input.is_empty() {
            if input.peek(kw::about) {
                let about: kw::about = input.parse()?;
                input.parse::<Token![=]>()?;
                let rest: T2 = input.parse()?;
                if rest.is_empty() {
                    return Err(Error::new(about.span, "`about =` needs the question the answer is about"));
                }
                args.about = Some((about.span, rest));
                break;
            }
            args.words.push(if input.peek(kw::set) {
                Word::Set(input.parse::<kw::set>()?.span)
            } else if input.peek(kw::upstream) {
                Word::Upstream(input.parse::<kw::upstream>()?.span)
            } else if input.peek(kw::state) {
                Word::State(input.parse::<kw::state>()?.span)
            } else {
                Word::Unknown(input.call(Ident::parse_any)?.span())
            });
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(args)
    })
}

fn field_plan(f: &Field, allow_basis: bool) -> Result<Plan> {
    // A field has one role: in the question, resting on an answer, or resting on outside state.
    #[derive(PartialEq)]
    enum Role {
        Upstream,
        State,
    }
    let mut role: Option<(Role, Span)> = None;
    let mut about: Option<(Span, T2)> = None;
    for attr in f.attrs.iter().filter(|a| a.path().is_ident("question")) {
        let args = field_args(attr)?;
        for word in args.words {
            match word {
                // `set` used to be a flag on a `Vec`. The id then ignored the order and the repeats while
                // the function was still handed the `Vec` as built, so one id stood for questions the
                // function answered differently. The collection's type is the one spot where both can agree.
                Word::Set(span) => {
                    return Err(Error::new(
                        span,
                        "`set` is gone: a set is a `BTreeSet<T>` and a map a `BTreeMap<K, V>`, and they need no attribute (delete it if the field already is one). A `Vec` marked `set` is what let one id stand for lists your function answers differently: collect it into a `BTreeSet` when you build the question, so the value your function reads is exactly the value the id was made from. For a collection of answers use `AnswerSet`",
                    ))
                }
                Word::Upstream(span) | Word::State(span) if !allow_basis => {
                    return Err(Error::new(
                        span,
                        "only a question (derive(Question)) can rest on something; a plain value (derive(Encode)) is all question",
                    ))
                }
                Word::Upstream(span) | Word::State(span) => {
                    let r = if matches!(word, Word::Upstream(_)) { Role::Upstream } else { Role::State };
                    if role.replace((r, span)).is_some() {
                        return Err(Error::new(span, "a field has one role; this one is already marked"));
                    }
                }
                Word::Unknown(span) => {
                    return Err(Error::new(
                        span,
                        "unknown field attribute; the choices are `upstream, about = <what the answer is about>`, `state`, or none (then the field is part of the question)",
                    ))
                }
            }
        }
        if let Some(a) = args.about {
            if !allow_basis {
                return Err(Error::new(a.0, "only a question (derive(Question)) can rest on something; a plain value (derive(Encode)) is all question"));
            }
            if about.replace(a).is_some() {
                return Err(Error::new(attr.span(), "`about` given twice"));
            }
        }
    }
    Ok(match (role, about) {
        (None, None) => Plan::Plain,
        (None, Some((sp, _))) => return Err(Error::new(sp, "`about` belongs on an `upstream` field: it says what the answer held there must be about")),
        (Some((Role::State, _)), None) => Plan::State,
        (Some((Role::State, sp)), Some(_)) => return Err(Error::new(sp, "`about` is for an `upstream` field; a `state` is read from outside and is about nothing in the question")),
        (Some((Role::Upstream, sp)), None) => {
            return Err(Error::new(
                sp,
                "an upstream field must say what its answer is about: `#[question(upstream, about = <a question of the type the answer is about, built from this question's own fields>)]`. Hold the question in a field and write `about = self.that_field`, or build it from fields you have (`about = DocId(self.at.doc)`); an `Option` of answers is about one question, a `Vec` or `AnswerSet` of answers is about a `Vec` of them. If this question's fields do not say what the answer is about, the question is missing a field: add it",
            ))
        }
        (Some((Role::Upstream, _)), Some((_, tokens))) => Plan::Upstream(tokens),
    })
}

/// The code for one field, as a call on the `Record` (`r`) that orders fields by name. A field of the
/// question is written as its name and its value; a field the answer rests on is not in the id, so it
/// goes to the basis, filed under its name.
fn field_code(slot: &Slot, allow_basis: bool) -> Result<T2> {
    let a = &slot.access;
    let name = &slot.name;
    Ok(match field_plan(slot.field, allow_basis)? {
        Plan::Plain => quote!(r.field(#name, |e| ::attest::Encode::__encode(&#a, e));),
        Plan::Upstream(about) => quote!(r.rest(#name, &#a, &(#about));),
        Plan::State => quote!(r.state(#name, &#a);),
    })
}

fn expand_encode(input: DeriveInput) -> Result<T2> {
    let name = &input.ident;
    // The module path is in the name, so `usd::Money(500)` and `eur::Money(500)` are two values; it
    // cannot collide with a question's kind either, which has no `::` in it.
    let name_text = name.to_string();
    let type_name = quote!(::core::concat!(::core::module_path!(), "::", #name_text));
    let body = match &input.data {
        Data::Struct(s) => {
            refuse_positional(&s.fields, name)?;
            let slots = fields_slots(&s.fields, |i, id| match id {
                Some(id) => quote!(self.#id),
                None => {
                    let ix = Index::from(i);
                    quote!(self.#ix)
                }
            })?;
            let code = slots.iter().map(|s| field_code(s, false)).collect::<Result<Vec<_>>>()?;
            quote!(e.record(|r| { #(#code)* });)
        }
        Data::Enum(en) => {
            let mut arms = Vec::new();
            for v in &en.variants {
                refuse_positional(&v.fields, &v.ident)?;
                let vname = &v.ident;
                let vtext = vname.to_string();
                // Bindings are renamed so a field called `e` cannot shadow the encoder.
                let bind = |i: usize, _: Option<&Ident>| {
                    let b = Ident::new(&format!("__f{i}"), Span::call_site());
                    quote!((*#b))
                };
                let slots = fields_slots(&v.fields, bind)?;
                let code = slots.iter().map(|s| field_code(s, false)).collect::<Result<Vec<_>>>()?;
                let pat = match &v.fields {
                    Fields::Named(n) => {
                        let pairs = n
                            .named
                            .iter()
                            .enumerate()
                            .map(|(i, f)| {
                                let id = f.ident.as_ref().ok_or_else(|| Error::new(f.span(), "a braced field with no name"))?;
                                let b = Ident::new(&format!("__f{i}"), Span::call_site());
                                Ok(quote!(#id: #b))
                            })
                            .collect::<Result<Vec<_>>>()?;
                        quote!(Self::#vname { #(#pairs),* })
                    }
                    Fields::Unnamed(u) => {
                        let ids = (0..u.unnamed.len()).map(|i| Ident::new(&format!("__f{i}"), Span::call_site()));
                        quote!(Self::#vname(#(#ids),*))
                    }
                    Fields::Unit => quote!(Self::#vname),
                };
                arms.push(quote!(#pat => { e.name(#vtext); e.record(|r| { #(#code)* }); }));
            }
            quote!(match self { #(#arms)* })
        }
        Data::Union(_) => return Err(Error::new(name.span(), "derive(Encode) supports structs and enums, not unions")),
    };
    let (ig, tg, wc) = input.generics.split_for_impl();
    Ok(quote! {
        impl #ig ::attest::__private::Sealed<::attest::__private::tag::Encode> for #name #tg #wc {}
        impl #ig ::attest::Encode for #name #tg #wc {
            fn __encode(&self, e: &mut ::attest::__private::Encoder) {
                e.nested(#type_name, |e| { #body });
            }
        }
    })
}

/// One word of the struct's `#[question(..)]`: `kind = "..."` or `output = Type`. Typed keywords, like the field
/// attribute's, so no string decides which word it was. `output` takes a type, which is not an expression
/// (`Vec<String>` does not parse as one), so the attribute is read with its own parser instead of `Meta`.
enum StructWord {
    Kind(Span, LitStr),
    Output(Span, Box<syn::Type>),
}

impl syn::parse::Parse for StructWord {
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        if input.peek(kw::kind) {
            let word: kw::kind = input.parse()?;
            input.parse::<Token![=]>()?;
            // `LitStr` and not `Expr`: a literal that a `macro_rules!` passes in as `$kind:literal` arrives inside an invisible
            // group, which the literal parser sees through and an expression parser does not.
            let lit: LitStr = input.parse().map_err(|e| Error::new(e.span(), "`kind` must be a string literal"))?;
            Ok(StructWord::Kind(word.span, lit))
        } else if input.peek(kw::output) {
            let word: kw::output = input.parse()?;
            input.parse::<Token![=]>()?;
            Ok(StructWord::Output(word.span, Box::new(input.parse()?)))
        } else {
            Err(input.error("the struct attribute is `#[question(kind = \"example.thing.v1\", output = AnswerType)]`"))
        }
    }
}

fn expand_question(input: DeriveInput) -> Result<T2> {
    let mut kind: Option<LitStr> = None;
    let mut output: Option<syn::Type> = None;
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("question")) {
        for word in attr.parse_args_with(Punctuated::<StructWord, Token![,]>::parse_terminated)? {
            match word {
                StructWord::Kind(span, s) => {
                    if kind.replace(s).is_some() {
                        return Err(Error::new(span, "`kind` given twice"));
                    }
                }
                StructWord::Output(span, t) => {
                    if output.replace(*t).is_some() {
                        return Err(Error::new(span, "`output` given twice"));
                    }
                }
            }
        }
    }
    let kind = kind.ok_or_else(|| {
        Error::new(
            input.ident.span(),
            "a question needs a name: `#[question(kind = \"example.thing.v1\", output = AnswerType)]` (lowercase, in one script, letters, digits and . _ - :; bump the version when what the fields MEAN changes: adding, removing or renaming a field already changes the id)",
        )
    })?;
    // A question names its answer. If the meaning of `Output` changes, the attestor's version moves with it: the id does not hold the answer type.
    let output = output.ok_or_else(|| {
        Error::new(
            input.ident.span(),
            "a question needs the type of its answer: `#[question(kind = \"example.thing.v1\", output = AnswerType)]`. If the meaning of `output` changes, bump the attestor's version (and a storing crate's table version): the id does not hold the answer type",
        )
    })?;
    if let Some(why) = kind_problem(&kind.value()) {
        return Err(Error::new(kind.span(), format!("a question kind {why}")));
    }
    let slots = struct_slots(&input, "Question")?;
    let plans = slots.iter().map(|s| field_plan(s.field, true)).collect::<Result<Vec<_>>>()?;
    let rests_on_something = plans.iter().any(|p| matches!(p, Plan::Upstream(_) | Plan::State));
    let is_about_something = plans.iter().any(|p| matches!(p, Plan::Plain));
    if rests_on_something && !is_about_something {
        return Err(Error::new(
            input.ident.span(),
            "a question whose every field is something it rests on has the same id for every instance (the id is the kind alone), so one row would stand for all of them. Add a field that says what the question is about (the document's id, the pair's names)",
        ));
    }
    let body = slots.iter().map(|s| field_code(s, true)).collect::<Result<Vec<_>>>()?;
    let name = &input.ident;
    let (ig, tg, wc) = input.generics.split_for_impl();
    // Two questions in one module with one kind would share ids and serve each other's answers.
    // A const per kind makes that a duplicate-definition error. The name leads with the kind
    // as text, so the compiler's complaint says which kind is doubled; the hex that follows keeps
    // "a.b" and "a_b" different.
    let readable: String = kind.value().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    let trap = Ident::new(
        &format!("__ATTEST_KIND_{readable}__{}", kind.value().bytes().map(|b| format!("{b:02x}")).collect::<String>()),
        Span::call_site(),
    );
    // `Question::named(fields that are part of it)`: the question's identity without what it rests on, so an `about`
    // can name a question whose upstream answers or state the naming question does not hold. Not for a generic question
    // (its parameters would have to be named too).
    let named = if input.generics.params.is_empty() {
        let plain: Vec<_> = slots.iter().zip(&plans).filter(|(_, p)| matches!(p, Plan::Plain)).map(|(sl, _)| sl).collect();
        let named_args = plain.iter().map(|sl| {
            let id = Ident::new(&if sl.name.chars().all(|c| c.is_ascii_digit()) { format!("_{}", sl.name) } else { sl.name.clone() }, Span::call_site());
            (id, &sl.field.ty, sl.name.clone())
        });
        let args = named_args.clone().map(|(id, ty, _)| quote!(#id: #ty));
        let writes = named_args.map(|(id, _, nm)| quote!(r.field(#nm, |e| ::attest::Encode::__encode(&#id, e));));
        quote! {
            impl #name {
                /// The question made of exactly these fields (the ones that are part of it, in the order they are
                /// declared), for an `about` that names a question without holding what it rests on.
                #[allow(dead_code)]
                pub fn named(#(#args),*) -> ::attest::__private::Named<Self> {
                    ::attest::__private::Named::new(|e| e.nested(<Self as ::attest::Question>::KIND, |e| e.record(|r| { #(#writes)* })))
                }
            }
        }
    } else {
        quote!()
    };
    Ok(quote! {
        #[allow(non_upper_case_globals, dead_code)]
        const #trap: () = ();
        #named
        impl #ig ::attest::__private::Sealed<::attest::__private::tag::Encode> for #name #tg #wc {}
        impl #ig ::attest::__private::Sealed<::attest::__private::tag::Question> for #name #tg #wc {}
        impl #ig ::attest::Encode for #name #tg #wc {
            fn __encode(&self, e: &mut ::attest::__private::Encoder) {
                e.nested(<Self as ::attest::Question>::KIND, |e| e.record(|r| { #(#body)* }));
            }
        }
        impl #ig ::attest::Question for #name #tg #wc {
            const KIND: &'static str = #kind;
            type Output = #output;
        }
    })
}
