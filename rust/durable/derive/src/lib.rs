//! Declaration identity and typed adapters for Durable's handler registrations.
use proc_macro::TokenStream;
use quote::{format_ident, quote};
use syn::{parse_macro_input, spanned::Spanned, FnArg, ItemFn, LitInt, LitStr};

#[proc_macro_attribute]
pub fn handler(args: TokenStream, input: TokenStream) -> TokenStream {
    let mut name: Option<LitStr> = None;
    let mut attempts = 1_u32;
    let mut seen_attempts = false;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("name") && name.is_none() {
            let value: LitStr = meta.value()?.parse()?;
            if value.value().trim().is_empty() {
                return Err(meta.error("handler name cannot be empty"));
            }
            name = Some(value);
            Ok(())
        } else if meta.path.is_ident("max_attempts") && !seen_attempts {
            seen_attempts = true;
            attempts = meta.value()?.parse::<LitInt>()?.base10_parse()?;
            if attempts == 0 {
                return Err(
                    meta.error("max_attempts includes the first attempt and must be positive")
                );
            }
            Ok(())
        } else {
            Err(meta.error("expected one name or max_attempts option"))
        }
    });
    parse_macro_input!(args with parser);
    let mut function = parse_macro_input!(input as ItemFn);
    let signature = &function.sig;
    if signature.asyncness.is_none()
        || signature.inputs.len() != 2
        || !signature.generics.params.is_empty()
        || signature.unsafety.is_some()
        || signature.abi.is_some()
        || signature.variadic.is_some()
    {
        return syn::Error::new(
            signature.span(),
            "a handler must be a non-generic async function with input and context arguments",
        )
        .into_compile_error()
        .into();
    }
    let types: Vec<_> = signature
        .inputs
        .iter()
        .filter_map(|arg| match arg {
            FnArg::Typed(arg) => Some(arg.ty.clone()),
            FnArg::Receiver(_) => None,
        })
        .collect();
    let [input_type, context_type] = types.as_slice() else {
        return syn::Error::new(signature.span(), "a handler cannot take self")
            .into_compile_error()
            .into();
    };

    let original = signature.ident.clone();
    let body = format_ident!("__durable_{}", original);
    let visibility = function.vis.clone();
    let attrs = function.attrs.clone();
    function.sig.ident = body.clone();
    function.vis = syn::Visibility::Inherited;
    let identity = match name {
        Some(value) => quote!(#value),
        None => quote!(concat!(module_path!(), "::", stringify!(#original))),
    };
    quote! {
        #function
        #(#attrs)*
        #[allow(non_upper_case_globals)]
        #visibility const #original: ::durable::__durable::Handler<#input_type, #context_type> =
            ::durable::__durable::Handler::new(#identity, #attempts, |input, ctx| Box::pin(#body(input, ctx)));
    }.into()
}
