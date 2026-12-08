//! The `Choices` derive for `ai-client`. Use it through `ai_client::Choices`, never directly: the generated code
//! names `::ai_client::...` and `::ai_client::__ai_client`.
//!
//! The one job of this crate is that Jev's option keys, the fallback prompt's allowed values and the decoder are
//! ONE list. A closed answer cannot be written by hand, so there is no `Deserialize` that accepts a key Jev was
//! never offered, and no schema that forgets one.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as T2;
use quote::quote;
use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::{parse_macro_input, Attribute, Data, DeriveInput, Error, Fields, LitStr, Result};

/// Make a fieldless enum a closed question for `ai-client`. The key of an option is its variant name in snake_case
/// (`HasDecision` is `has_decision`); `#[choice("..")]` on a variant is the description Jev is told for it, and a
/// variant without one is described by its key. The derive also implements `Deserialize` (a string that is one of
/// the keys, nothing else) and `JsonSchema` (a string enum of the keys, sorted), so the three can never disagree.
#[proc_macro_derive(Choices, attributes(choice))]
pub fn derive_choices(ts: TokenStream) -> TokenStream {
    expand(parse_macro_input!(ts as DeriveInput)).unwrap_or_else(Error::into_compile_error).into()
}

struct ChoiceVariant {
    ident: syn::Ident,
    key: String,
    description: Option<String>,
}

fn expand(input: DeriveInput) -> Result<T2> {
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(Error::new(input.generics.span(), "a closed question cannot be generic"));
    }
    let Data::Enum(data) = &input.data else {
        return Err(Error::new(input.ident.span(), "`Choices` is for a fieldless enum: a question's options are its variants"));
    };

    let mut options: Vec<ChoiceVariant> = Vec::with_capacity(data.variants.len());
    for variant in &data.variants {
        if !matches!(variant.fields, Fields::Unit) {
            return Err(Error::new(variant.span(), "an option carries no data: the model picks one of a few names"));
        }
        let key = snake_case(&variant.ident.unraw().to_string());
        if let Some(clash) = options.iter().find(|o| o.key == key) {
            return Err(Error::new(
                variant.ident.span(),
                format!("`{}` and `{}` both become the option key `{key}`", clash.ident, variant.ident),
            ));
        }
        options.push(ChoiceVariant { ident: variant.ident.clone(), key, description: description(&variant.attrs)? });
    }
    if options.len() < 2 {
        return Err(Error::new(input.ident.span(), "a question with fewer than two options decides nothing"));
    }

    let name = &input.ident;
    let name_text = name.to_string();

    // The table is declared order: ai-client sorts what it sends, so a reorder of the variants moves no digest.
    let table = options.iter().map(|o| {
        let key = &o.key;
        match &o.description {
            Some(text) => quote! { ::ai_client::__ai_client::ChoiceOption::new(#key, ::core::option::Option::Some(#text)) },
            None => quote! { ::ai_client::__ai_client::ChoiceOption::new(#key, ::core::option::Option::None) },
        }
    });
    let key_arms = options.iter().map(|o| {
        let (ident, key) = (&o.ident, &o.key);
        quote! { #name::#ident => #key }
    });
    let decode_arms = options.iter().map(|o| {
        let (ident, key) = (&o.ident, &o.key);
        quote! { #key => ::core::result::Result::Ok(#name::#ident) }
    });
    let mut sorted: Vec<&str> = options.iter().map(|o| o.key.as_str()).collect();
    sorted.sort_unstable();

    Ok(quote! {
        impl ::ai_client::__ai_client::Sealed for #name {}

        impl ::ai_client::Choices for #name {
            const OPTIONS: &'static [::ai_client::__ai_client::ChoiceOption] = &[ #(#table),* ];

            fn key(self) -> &'static str {
                match self { #(#key_arms),* }
            }
        }

        impl<'de> ::ai_client::__ai_client::serde::Deserialize<'de> for #name {
            fn deserialize<D>(deserializer: D) -> ::core::result::Result<Self, D::Error>
            where
                D: ::ai_client::__ai_client::serde::Deserializer<'de>,
            {
                let text = <::std::string::String as ::ai_client::__ai_client::serde::Deserialize>::deserialize(deserializer)?;
                match text.as_str() {
                    #(#decode_arms,)*
                    // The reply's own words stay out of the error: a vendor's text never travels in one.
                    _ => ::core::result::Result::Err(<D::Error as ::ai_client::__ai_client::serde::de::Error>::custom(
                        "not one of the options asked",
                    )),
                }
            }
        }

        impl ::ai_client::__ai_client::schemars::JsonSchema for #name {
            fn schema_name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#name_text)
            }

            fn inline_schema() -> bool {
                true
            }

            fn json_schema(_generator: &mut ::ai_client::__ai_client::schemars::SchemaGenerator) -> ::ai_client::__ai_client::schemars::Schema {
                ::ai_client::__ai_client::schemars::json_schema!({ "type": "string", "enum": [ #(#sorted),* ] })
            }
        }
    })
}

fn description(attrs: &[Attribute]) -> Result<Option<String>> {
    let mut found: Option<String> = None;
    for attr in attrs.iter().filter(|a| a.path().is_ident("choice")) {
        if found.is_some() {
            return Err(Error::new(attr.span(), "one `#[choice(..)]` per option"));
        }
        let text: LitStr = attr.parse_args().map_err(|e| Error::new(e.span(), "write `#[choice(\"what this option means\")]`"))?;
        if text.value().trim().is_empty() {
            return Err(Error::new(text.span(), "an empty description tells Jev nothing; leave the attribute off to describe the option by its key"));
        }
        found = Some(text.value());
    }
    Ok(found)
}

/// `HasDecision` is `has_decision`; `URLKind` is `url_kind`; `Part2` is `part2`. A word boundary is a lowercase
/// letter or digit before an uppercase one, or the last capital of a run before a lowercase letter.
fn snake_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    let mut before: Option<char> = None;
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        if let (true, Some(before)) = (c.is_uppercase(), before) {
            let word_break = before.is_lowercase()
                || before.is_ascii_digit()
                || (before.is_uppercase() && chars.peek().copied().is_some_and(char::is_lowercase));
            if word_break {
                out.push('_');
            }
        }
        out.extend(c.to_lowercase());
        before = Some(c);
    }
    out
}
