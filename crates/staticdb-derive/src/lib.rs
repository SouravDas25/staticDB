//! `#[derive(Record)]` for structs that are saved with `StaticDB`. Programs use it through `staticdb`.

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Error, Result};

/// Says where a struct is in its collection: by the field with `#[key]`, and by the one with
/// `#[partition_key]` if there is one.
#[proc_macro_derive(Record, attributes(key, partition_key))]
pub fn derive_record(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = syn::parse_macro_input!(input as DeriveInput);
    let result = record(&input).unwrap_or_else(Error::into_compile_error);
    result.into()
}

fn record(input: &DeriveInput) -> Result<TokenStream> {
    let name = &input.ident;
    let Data::Struct(data) = &input.data else {
        return Err(Error::new_spanned(name, "only a struct can be a record"));
    };
    if !input.generics.params.is_empty() {
        let problem = "a record cannot have generics or lifetimes";
        return Err(Error::new_spanned(&input.generics, problem));
    }
    let (mut key, mut partition_key) = (None, None);
    for (member, field) in data.fields.members().zip(&data.fields) {
        let mut attributes = 0;
        for attribute in &field.attrs {
            let part = match attribute.path() {
                path if path.is_ident("key") => &mut key,
                path if path.is_ident("partition_key") => &mut partition_key,
                _ => continue,
            };
            attribute.meta.require_path_only()?;
            attributes += 1;
            let ty = &field.ty;
            // If the type does not fit, the compiler points at the field.
            let bytes = quote_spanned! {ty.span()=>
                <#ty as ::core::convert::AsRef<[u8]>>::as_ref(&self.#member)
            };
            if part.replace(bytes).is_some() || attributes > 1 {
                let problem =
                    "there can be one `#[key]` and one `#[partition_key]`, on different fields";
                return Err(Error::new_spanned(attribute, problem));
            }
        }
    }
    let Some(key) = key else {
        return Err(Error::new_spanned(name, "one field needs `#[key]`"));
    };
    let (keys, address) = match partition_key {
        Some(partition_key) => (quote!(WithPartition), quote!((#partition_key, #key))),
        None => (quote!(Plain), key),
    };
    Ok(quote! {
        #[automatically_derived]
        impl ::staticdb::Record for #name {
            const KEYS: ::staticdb::Keys = ::staticdb::Keys::#keys;

            fn address(&self) -> ::staticdb::Address<'_> {
                ::staticdb::Address::from(#address)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key of the wrong type is noticed by the compiler, see `Record` in `staticdb`.
    #[test]
    fn a_wrong_struct_gives_a_clear_error() {
        for (code, problem) in [
            ("struct A { #[key] a: String }", None),
            ("struct A { #[partition_key] a: X, #[key] b: X }", None),
            ("struct A(u32, #[serde(default)] #[key] String);", None),
            ("struct A { a: String }", Some("needs `#[key]`")),
            ("struct A { #[partition_key] a: X }", Some("needs `#[key]`")),
            ("struct A;", Some("needs `#[key]`")),
            (
                "struct A { #[key] a: X, #[key] b: X }",
                Some("one `#[key]`"),
            ),
            ("struct A { #[key] #[key] a: X }", Some("one `#[key]`")),
            (
                "struct A { #[key] a: X, #[partition_key] b: X, #[partition_key] c: X }",
                Some("one `#[partition_key]`"),
            ),
            (
                "struct A { #[key] #[partition_key] a: X }",
                Some("different fields"),
            ),
            ("struct A { #[key(a)] a: X }", Some("unexpected token")),
            ("struct A<T> { #[key] a: T }", Some("generics")),
            ("struct A<'a> { #[key] a: &'a str }", Some("lifetimes")),
            ("enum A { B { #[key] a: X } }", Some("only a struct")),
        ] {
            let result = record(&syn::parse_str(code).unwrap());
            match (result, problem) {
                (Ok(_), None) => {}
                (Err(error), Some(problem)) => {
                    let text = error.to_string();
                    assert!(text.contains(problem), "{code}: {text}");
                }
                (result, _) => panic!("{code}: {result:?}"),
            }
        }
    }
}
