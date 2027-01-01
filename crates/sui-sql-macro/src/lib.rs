// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use proc_macro::TokenStream;

use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::Error;
use syn::Expr;
use syn::LitStr;
use syn::Result;
use syn::Token;
use syn::Type;
use syn::parse::Parse;
use syn::parse::ParseStream;
use syn::punctuated::Punctuated;

use crate::lexer::Lexer;
use crate::parser::Format;
use crate::parser::Parser;

mod lexer;
mod parser;

/// Rust syntax for `sql!(as T, "format", binds,*)`
struct SqlInput {
    return_: Type,
    format_: LitStr,
    binds: Punctuated<Expr, Token![,]>,
}

/// Rust syntax for `query!("format", binds,*)`.
struct QueryInput {
    format_: LitStr,
    binds: Punctuated<Expr, Token![,]>,
}

impl Parse for SqlInput {
    fn parse(input: ParseStream) -> Result<Self> {
        input.parse::<Token![as]>()?;
        let return_ = input.parse()?;
        input.parse::<Token![,]>()?;
        let format_ = input.parse()?;

        if input.is_empty() {
            return Ok(Self {
                return_,
                format_,
                binds: Punctuated::new(),
            });
        }

        input.parse::<Token![,]>()?;
        let binds = Punctuated::parse_terminated(input)?;

        Ok(Self {
            return_,
            format_,
            binds,
        })
    }
}

impl Parse for QueryInput {
    fn parse(input: ParseStream) -> Result<Self> {
        let format_ = input.parse()?;

        if input.is_empty() {
            return Ok(Self {
                format_,
                binds: Punctuated::new(),
            });
        }

        input.parse::<Token![,]>()?;
        let binds = Punctuated::parse_terminated(input)?;

        Ok(Self { format_, binds })
    }
}

/// Every binder in the format string needs exactly one bind and vice versa. Without this check the
/// extra binders or binds are silently dropped by the `zip` that builds the query.
fn check_bind_count(format_: &LitStr, binders: usize, binds: usize) -> Result<()> {
    if binders == binds {
        return Ok(());
    }

    Err(Error::new(
        format_.span(),
        format!("Format string has {binders} binder(s) but {binds} bind(s) were given"),
    ))
}

/// The `sql!` macro is used to construct a `diesel::SqlLiteral<T>` using a format string to
/// describe the SQL snippet with the following syntax:
///
/// ```rust,ignore
/// sql!(as T, "format", binds,*)
/// ```
///
/// `T` is the `SqlType` that the literal will be interpreted as, as a Rust expression. The format
/// string introduces binders with curly braces, surrounding the `SqlType` of the bound value. This
/// type is given as a string which must correspond to a type in the `diesel::sql_types` module.
/// Bound values follow in the order matching their binders in the string:
///
/// ```rust,ignore
/// sql!(as Bool, "{BigInt} <= foo AND foo < {BigInt}", 5, 10)
/// ```
///
/// The above macro invocation will generate the following code:
///
/// ```rust,ignore
/// sql::<Bool>("")
///    .bind::<BigInt, _>(5)
///    .sql(" <= foo AND foo < ")
///    .bind::<BigInt, _>(10)
///    .sql("")
/// ```
#[proc_macro]
pub fn sql(input: TokenStream) -> TokenStream {
    sql_impl(input.into()).into()
}

fn sql_impl(input: TokenStream2) -> TokenStream2 {
    let SqlInput {
        return_,
        format_,
        binds,
        ..
    } = match syn::parse2(input) {
        Ok(input) => input,
        Err(err) => return err.into_compile_error(),
    };

    let format_str = format_.value();
    let lexemes: Vec<_> = Lexer::new(&format_str).collect();
    let Format { head, tail } = match Parser::new(&lexemes).format() {
        Ok(format) => format,
        Err(err) => {
            return Error::new(format_.span(), err).into_compile_error();
        }
    };

    if let Err(err) = check_bind_count(&format_, tail.len(), binds.len()) {
        return err.into_compile_error();
    }

    let mut tokens = quote! {
        ::diesel::dsl::sql::<#return_>(#head)
    };

    // Intentional zip: proc-macro crate, zip_debug_eq not applicable at compile time
    #[allow(clippy::disallowed_methods)]
    for (expr, (ty, suffix)) in binds.iter().zip(tail) {
        tokens.extend(if let Some(ty) = ty {
            quote! {
                .bind::<::diesel::sql_types::#ty, _>(#expr)
                .sql(#suffix)
            }
        } else {
            // No type was provided for the bind parameter, so we use `Untyped` which will report
            // an error because it doesn't implement `SqlType`.
            quote! {
                .bind::<::diesel::sql_types::Untyped, _>(#expr)
                .sql(#suffix)
            }
        });
    }

    tokens
}

/// The `query!` macro constructs a value that implements `diesel::query_builder::Query` -- a full
/// SQL query, defined by a format string and binds with the following syntax:
///
/// ```rust,ignore
/// query!("format", binds,*)
/// ```
///
/// The format string introduces binders with curly braces. An empty binder interpolates another
/// query at that position, otherwise the binder is expected to contain a `SqlType` for a value
/// that will be bound into the query, given a string which must correspond to a type in the
/// `diesel::sql_types` module. Bound values or queries to interpolate follow in the order matching
/// their binders in the string:
///
/// ```rust,ignore
/// query!("SELECT * FROM foo WHERE {BigInt} <= cursor AND {}", 5, query!("cursor < {BigInt}", 10))
/// ```
///
/// The above macro invocation will generate the following SQL query:
///
/// ```sql
/// SELECT * FROM foo WHERE $1 <= cursor AND cursor < $2 -- binds [5, 10]
/// ```
#[proc_macro]
pub fn query(input: TokenStream) -> TokenStream {
    query_impl(input.into()).into()
}

fn query_impl(input: TokenStream2) -> TokenStream2 {
    let QueryInput { format_, binds } = match syn::parse2(input) {
        Ok(input) => input,
        Err(err) => return err.into_compile_error(),
    };

    let format_str = format_.value();
    let lexemes: Vec<_> = Lexer::new(&format_str).collect();
    let Format { head, tail } = match Parser::new(&lexemes).format() {
        Ok(format) => format,
        Err(err) => {
            return Error::new(format_.span(), err).into_compile_error();
        }
    };

    if let Err(err) = check_bind_count(&format_, tail.len(), binds.len()) {
        return err.into_compile_error();
    }

    let mut tokens = quote! {
        ::sui_pg_db::query::Query::new(#head)
    };

    // Intentional zip: proc-macro crate, zip_debug_eq not applicable at compile time
    #[allow(clippy::disallowed_methods)]
    for (expr, (ty, suffix)) in binds.iter().zip(tail) {
        tokens.extend(if let Some(ty) = ty {
            // If there is a type, this interpolation is for a bind.
            quote! {
                .bind::<::diesel::sql_types::#ty, _>(#expr)
                .sql(#suffix)
            }
        } else {
            // Otherwise, we are interpolating another query.
            quote! {
                .query(#expr)
                .sql(#suffix)
            }
        });
    }

    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_error(tokens: TokenStream2) -> bool {
        tokens.to_string().contains("compile_error")
    }

    #[test]
    fn test_sql_bind_count() {
        assert!(!is_error(sql_impl(quote!(as Bool, "{BigInt} < foo", 5))));
        assert!(is_error(sql_impl(
            quote!(as Bool, "{BigInt} < foo AND foo < {BigInt}", 5)
        )));
        assert!(is_error(sql_impl(quote!(as Bool, "{BigInt} < foo", 5, 10))));
    }

    #[test]
    fn test_query_bind_count() {
        assert!(!is_error(query_impl(quote!("SELECT {BigInt}", 5))));
        assert!(is_error(query_impl(quote!("SELECT {BigInt}, {BigInt}", 5))));
        assert!(is_error(query_impl(quote!("SELECT 1", 5))));
    }
}
