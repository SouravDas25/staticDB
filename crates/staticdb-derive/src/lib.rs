//! `#[derive(Record)]` for structs that are saved with `StaticDB`. Programs use it through `staticdb`.

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    Attribute, Data, DeriveInput, Error, Expr, ExprLit, Field, Fields, Lit, Meta, Result, Token,
};

/// Says where a struct is in its collection: by the field with `#[id]`, and by the one with
/// `#[partition_key]` if there is one.
#[proc_macro_derive(Record, attributes(id, partition_key))]
pub fn derive_record(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = syn::parse_macro_input!(input as DeriveInput);
    let result = record(&input).unwrap_or_else(Error::into_compile_error);
    result.into()
}

fn record(input: &DeriveInput) -> Result<TokenStream> {
    let struct_name = &input.ident;
    let Data::Struct(data) = &input.data else {
        let problem = "only a struct can be a record";
        return Err(Error::new_spanned(struct_name, problem));
    };
    let Fields::Named(fields) = &data.fields else {
        let problem = "the fields of a record need names, because they are saved with them";
        return Err(Error::new_spanned(struct_name, problem));
    };
    if !input.generics.params.is_empty() {
        let problem = "a record cannot have generics or lifetimes";
        return Err(Error::new_spanned(&input.generics, problem));
    }
    let (mut id, mut partition_key) = (None, None);
    for field in &fields.named {
        let mut attributes = 0;
        for attribute in &field.attrs {
            let key = match attribute.path() {
                path if path.is_ident("id") => &mut id,
                path if path.is_ident("partition_key") => &mut partition_key,
                _ => continue,
            };
            attribute.meta.require_path_only()?;
            attributes += 1;
            if key.replace(field).is_some() || attributes > 1 {
                let problem =
                    "there can be one `#[id]` and one `#[partition_key]`, on different fields";
                return Err(Error::new_spanned(attribute, problem));
            }
        }
    }
    let Some(id) = id else {
        return Err(Error::new_spanned(struct_name, "one field needs `#[id]`"));
    };

    let are_renamed = are_renamed(input)?;
    let (id_name, id_field) = (saved_name(id, are_renamed)?, &id.ident);
    let id = as_key(id);
    let keys = if let Some(partition_key) = partition_key {
        let (name, field) = (
            saved_name(partition_key, are_renamed)?,
            &partition_key.ident,
        );
        let partition_key = as_key(partition_key);
        quote! {
            type PartitionKey<'a> = #partition_key::Borrowed<'a>;
            type Address<'a> = (#partition_key::Borrowed<'a>, #id::Borrowed<'a>);

            const PARTITION_KEY: ::core::option::Option<(&'static str, ::staticdb::KeyType)> =
                ::core::option::Option::Some((#name, #partition_key::TYPE));

            fn address(&self) -> Self::Address<'_> {
                (#partition_key::as_key(&self.#field), #id::as_key(&self.#id_field))
            }

            fn in_store(
                (partition_key, id): Self::Address<'_>,
            ) -> ::core::result::Result<::staticdb::Address<'_>, ::staticdb::Error> {
                let parts = (#partition_key::part(partition_key)?, #id::part(id)?);
                ::core::result::Result::Ok(::staticdb::Address::from(parts))
            }

            fn part(
                partition_key: Self::PartitionKey<'_>,
            ) -> ::core::result::Result<::staticdb::Part<'_>, ::staticdb::Error> {
                #partition_key::part(partition_key)
            }
        }
    } else {
        quote! {
            type PartitionKey<'a> = ::staticdb::NoPartitionKey;
            type Address<'a> = #id::Borrowed<'a>;

            const PARTITION_KEY: ::core::option::Option<(&'static str, ::staticdb::KeyType)> =
                ::core::option::Option::None;

            fn address(&self) -> Self::Address<'_> {
                #id::as_key(&self.#id_field)
            }

            fn in_store(
                id: Self::Address<'_>,
            ) -> ::core::result::Result<::staticdb::Address<'_>, ::staticdb::Error> {
                #id::part(id).map(::staticdb::Address::from)
            }

            fn part(
                partition_key: Self::PartitionKey<'_>,
            ) -> ::core::result::Result<::staticdb::Part<'_>, ::staticdb::Error> {
                match partition_key {}
            }
        }
    };
    Ok(quote! {
        #[automatically_derived]
        impl ::staticdb::Record for #struct_name {
            const ID: (&'static str, ::staticdb::KeyType) = (#id_name, #id::TYPE);

            #keys
        }
    })
}

/// If the type cannot be a key, the compiler points at the field.
fn as_key(Field { ty, .. }: &Field) -> TokenStream {
    quote_spanned!(ty.span()=> <#ty as ::staticdb::AsKey>)
}

type List = Punctuated<Meta, Token![,]>;

/// What the `#[serde(...)]` in front of a struct or a field say.
fn serde(attributes: &[Attribute]) -> Result<Vec<Meta>> {
    let mut all = Vec::new();
    for attribute in attributes {
        if attribute.path().is_ident("serde") {
            all.extend(attribute.parse_args_with(List::parse_terminated)?);
        }
    }
    Ok(all)
}

/// Whether the fields are saved under other names, unless they say one themselves.
fn are_renamed(input: &DeriveInput) -> Result<bool> {
    let mut are_renamed = false;
    for meta in serde(&input.attrs)? {
        let is = |name| meta.path().is_ident(name);
        if is("transparent") || is("into") {
            let problem = "a record has to be saved with the names of its fields";
            return Err(Error::new_spanned(meta, problem));
        }
        are_renamed |= is("rename_all") || is("rename_all_fields");
    }
    Ok(are_renamed)
}

/// The name of a key. It is saved with every object, always under the name of its field. Otherwise, the
/// collection and other programs would know it by another name than the objects.
fn saved_name(field: &Field, are_renamed: bool) -> Result<String> {
    let name = field.ident.as_ref().expect("all of them have names");
    let name = name.unraw().to_string();
    let is_own = |value: &Expr| match value {
        Expr::Lit(ExprLit {
            lit: Lit::Str(text),
            ..
        }) => text.value() == name,
        _ => false,
    };
    // For saving and for reading.
    let mut says_name = [false; 2];
    for meta in serde(&field.attrs)? {
        let word = meta.path().get_ident().map(ToString::to_string);
        let names = match (word.as_deref().unwrap_or_default(), &meta) {
            ("rename", Meta::List(list)) => list.parse_args_with(List::parse_terminated)?,
            ("rename", _) => List::from_iter([meta]),
            (word, _) if word == "flatten" || word.starts_with("skip") => {
                let problem = "a partition key or an ID has to be saved and read with every object";
                return Err(Error::new_spanned(meta, problem));
            }
            _ => continue,
        };
        for new in names {
            if !is_own(&new.require_name_value()?.value) {
                let problem =
                    "a partition key or an ID has to be saved under the name of its field";
                return Err(Error::new_spanned(new, problem));
            }
            says_name[0] |= !new.path().is_ident("deserialize");
            says_name[1] |= !new.path().is_ident("serialize");
        }
    }
    if are_renamed && says_name != [true; 2] {
        let problem = format!(
            "this would be saved under another name, so it needs `#[serde(rename = \"{name}\")]`"
        );
        return Err(Error::new_spanned(field, problem));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key of the wrong type is noticed by the compiler, see `Record` in `staticdb`.
    #[test]
    fn a_wrong_struct_gives_a_clear_error() {
        const ONE: &str = "one `#[id]` and one `#[partition_key]`, on different fields";
        const NAMES: &str = "with the names of its fields";
        const EVERY: &str = "saved and read with every object";
        const OTHER: &str = "under the name of its field";
        const OWN: &str = "needs `#[serde(rename = \"a\")]`";
        for (code, problem) in [
            ("struct A { #[id] a: String }", None),
            ("struct A { #[partition_key] a: X, #[id] b: X }", None),
            ("struct A { a: String }", Some("needs `#[id]`")),
            ("struct A { #[partition_key] a: X }", Some("needs `#[id]`")),
            ("struct A {}", Some("needs `#[id]`")),
            ("struct A { #[id] a: X, #[id] b: X }", Some(ONE)),
            ("struct A { #[id] #[id] a: X }", Some(ONE)),
            (
                "struct A { #[id] a: X, #[partition_key] b: X, #[partition_key] c: X }",
                Some(ONE),
            ),
            ("struct A { #[id] #[partition_key] a: X }", Some(ONE)),
            ("struct A { #[partition_key] #[id] a: X }", Some(ONE)),
            ("struct A { #[id(a)] a: X }", Some("unexpected token")),
            ("struct A<T> { #[id] a: T }", Some("generics")),
            ("struct A<'a> { #[id] a: &'a str }", Some("lifetimes")),
            ("enum A { B { #[id] a: X } }", Some("only a struct")),
            ("struct A(u32, #[id] String);", Some("need names")),
            ("struct A;", Some("need names")),
            // Names that are not the one of the field.
            (
                r#"struct A { #[id] #[serde(rename = "b")] a: X }"#,
                Some(OTHER),
            ),
            (
                r#"struct A { #[id] #[serde(default, rename(serialize = "b"))] a: X }"#,
                Some(OTHER),
            ),
            (
                r#"struct A { #[id] #[serde(rename(serialize = "a", deserialize = "b"))] a: X }"#,
                Some(OTHER),
            ),
            (
                r#"struct A { #[id] b: X, #[serde(rename = "b")] #[partition_key] a: X }"#,
                Some(OTHER),
            ),
            (
                r#"struct A { #[id] #[serde(rename = "r#type")] r#type: X }"#,
                Some(OTHER),
            ),
            (r#"struct A { #[id] #[serde(rename = "a")] a: X }"#, None),
            (
                r#"struct A { #[id] #[serde(rename = "type")] r#type: X }"#,
                None,
            ),
            (
                r#"struct A { #[id] #[serde(alias = "b", with = "c")] a: X }"#,
                None,
            ),
            (
                r#"struct A { #[id] a: X, #[serde(rename = "c", skip)] b: X }"#,
                None,
            ),
            // All of them have other names.
            (
                r#"#[serde(rename_all = "UPPERCASE")] struct A { #[id] a: X }"#,
                Some(OWN),
            ),
            (
                r#"#[serde(default)] #[serde(rename_all(serialize = "x"))] struct A { #[id] a: X }"#,
                Some(OWN),
            ),
            (
                r#"#[serde(rename_all_fields = "x")] struct A { #[id] a: X }"#,
                Some(OWN),
            ),
            (
                r#"#[serde(rename_all = "x")] struct A { #[id] #[serde(rename = "a")] a: X, #[partition_key] b: X }"#,
                Some("needs `#[serde(rename = \"b\")]`"),
            ),
            (
                r#"#[serde(rename_all = "x")] struct A { #[id] #[serde(rename(serialize = "a"))] a: X }"#,
                Some(OWN),
            ),
            (
                r#"#[serde(rename_all = "x")] struct A { #[id] #[serde(rename(serialize = "a", deserialize = "a"))] a: X }"#,
                None,
            ),
            (
                r#"#[serde(rename_all = "x")] struct A { #[id] #[serde(rename = "a")] a: X, b: X }"#,
                None,
            ),
            (r#"#[serde(rename = "B")] struct A { #[id] a: X }"#, None),
            // Not always, or without a name.
            ("struct A { #[id] #[serde(skip)] a: X }", Some(EVERY)),
            (
                "struct A { #[id] #[serde(skip_serializing)] a: X }",
                Some(EVERY),
            ),
            (
                "struct A { #[id] #[serde(skip_deserializing)] a: X }",
                Some(EVERY),
            ),
            (
                r#"struct A { #[id] a: X, #[partition_key] #[serde(skip_serializing_if = "f")] b: X }"#,
                Some(EVERY),
            ),
            ("struct A { #[id] #[serde(flatten)] a: X }", Some(EVERY)),
            ("#[serde(transparent)] struct A { #[id] a: X }", Some(NAMES)),
            (
                r#"#[serde(into = "B")] struct A { #[id] a: X }"#,
                Some(NAMES),
            ),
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
