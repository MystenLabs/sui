// Copyright (c) The Diem Core Contributors
// Copyright (c) The Move Contributors
// SPDX-License-Identifier: Apache-2.0

use anyhow::anyhow;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    str::FromStr,
};

use crate::lexer::*;
use move_command_line_common::files::FileHash;
use move_core_types::{account_address::AccountAddress, i256, runtime_value::MoveValue, u256};
use move_ir_types::{ast::*, location::*};
use move_symbol_pool::Symbol;

// FIXME: The following simplified version of ParseError copied from
// lalrpop-util should be replaced.

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ParseError<L, E> {
    InvalidToken { location: L, message: String },
    User { location: L, error: E },
}

impl<L, E> fmt::Display for ParseError<L, E>
where
    L: fmt::Display,
    E: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        use self::ParseError::*;
        match *self {
            User { ref error, .. } => write!(f, "{}", error),
            InvalidToken {
                ref location,
                ref message,
            } => write!(f, "Invalid token at {}: {}", location, message),
        }
    }
}

fn make_loc(file_hash: FileHash, start: usize, end: usize) -> Loc {
    Loc::new(file_hash, start as u32, end as u32)
}

fn current_token_loc(tokens: &Lexer) -> Loc {
    let start_loc = tokens.start_loc();
    make_loc(
        tokens.file_hash(),
        start_loc,
        start_loc + tokens.content().len(),
    )
}

fn spanned<T>(file_hash: FileHash, start: usize, end: usize, value: T) -> Spanned<T> {
    Spanned {
        loc: make_loc(file_hash, start, end),
        value,
    }
}

// Check for the specified token and consume it if it matches.
// Returns true if the token matches.
fn match_token(tokens: &mut Lexer, tok: Tok) -> Result<bool, ParseError<Loc, anyhow::Error>> {
    if tokens.peek() == tok {
        tokens.advance()?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn consume_token(tokens: &mut Lexer, tok: Tok) -> Result<(), ParseError<Loc, anyhow::Error>> {
    if tokens.peek() != tok {
        return Err(ParseError::InvalidToken {
            location: current_token_loc(tokens),
            message: format!("expected {:?}, not {:?}", tok, tokens.peek()),
        });
    }
    tokens.advance()?;
    Ok(())
}

fn adjust_token(
    tokens: &mut Lexer,
    list_end_tokens: &[Tok],
) -> Result<(), ParseError<Loc, anyhow::Error>> {
    if tokens.peek() == Tok::GreaterGreater && list_end_tokens.contains(&Tok::Greater) {
        tokens.replace_token(Tok::Greater, 1)?;
    }
    Ok(())
}

fn parse_comma_list<F, R>(
    tokens: &mut Lexer,
    list_end_tokens: &[Tok],
    parse_list_item: F,
    allow_trailing_comma: bool,
) -> Result<Vec<R>, ParseError<Loc, anyhow::Error>>
where
    F: Fn(&mut Lexer) -> Result<R, ParseError<Loc, anyhow::Error>>,
{
    let mut v = vec![];
    adjust_token(tokens, list_end_tokens)?;
    if !list_end_tokens.contains(&tokens.peek()) {
        loop {
            v.push(parse_list_item(tokens)?);
            adjust_token(tokens, list_end_tokens)?;
            if list_end_tokens.contains(&tokens.peek()) {
                break;
            }
            consume_token(tokens, Tok::Comma)?;
            adjust_token(tokens, list_end_tokens)?;
            if list_end_tokens.contains(&tokens.peek()) && allow_trailing_comma {
                break;
            }
        }
    }
    Ok(v)
}

fn parse_list<C, F, R>(
    tokens: &mut Lexer,
    mut parse_list_continue: C,
    parse_list_item: F,
) -> Result<Vec<R>, ParseError<Loc, anyhow::Error>>
where
    C: FnMut(&mut Lexer) -> Result<bool, ParseError<Loc, anyhow::Error>>,
    F: Fn(&mut Lexer) -> Result<R, ParseError<Loc, anyhow::Error>>,
{
    let mut v = vec![];
    loop {
        v.push(parse_list_item(tokens)?);
        if !parse_list_continue(tokens)? {
            break Ok(v);
        }
    }
}

fn parse_name(tokens: &mut Lexer) -> Result<Symbol, ParseError<Loc, anyhow::Error>> {
    if tokens.peek() != Tok::NameValue {
        return Err(ParseError::InvalidToken {
            location: current_token_loc(tokens),
            message: "expected Tok::NameValue".to_string(),
        });
    }
    let name = tokens.content();
    tokens.advance()?;
    Ok(Symbol::from(name))
}

fn parse_name_begin_ty(tokens: &mut Lexer) -> Result<Symbol, ParseError<Loc, anyhow::Error>> {
    if tokens.peek() != Tok::NameBeginTyValue {
        return Err(ParseError::InvalidToken {
            location: current_token_loc(tokens),
            message: "expected Tok::NameBeginTyValue".to_string(),
        });
    }
    let s = tokens.content();
    // The token includes a "<" at the end, so chop that off to get the name.
    let name = &s[..s.len() - 1];
    tokens.advance()?;
    Ok(Symbol::from(name))
}

// AccountAddress: AccountAddress = {
//     < s: r"0[xX][0-9a-fA-F]+" > => { ... }
// };

fn parse_account_address(
    tokens: &mut Lexer,
) -> Result<AccountAddress, ParseError<Loc, anyhow::Error>> {
    if !matches!(tokens.peek(), Tok::AccountAddressValue | Tok::NameValue) {
        return Err(ParseError::InvalidToken {
            location: current_token_loc(tokens),
            message: "expected Tok::AccountAddressValue".to_string(),
        });
    }
    let loc = current_token_loc(tokens);
    let addr = parse_address_literal(tokens, tokens.content(), loc).unwrap();
    tokens.advance()?;
    Ok(addr)
}

fn parse_address_literal(
    lexer: &Lexer,
    literal: &str,
    location: Loc,
) -> Result<AccountAddress, ParseError<Loc, anyhow::Error>> {
    let Some(addr) = AccountAddress::from_hex_literal(literal)
        .ok()
        .or_else(|| lexer.resolve_named_address(literal))
    else {
        return Err(ParseError::InvalidToken {
            location,
            message: format!("Invalid address '{}'", literal),
        });
    };
    Ok(addr)
}

// Var: Var = {
//     <n:Name> =>? Var::parse(n),
// };

fn parse_var_(tokens: &mut Lexer) -> Result<Var_, ParseError<Loc, anyhow::Error>> {
    Ok(Var_(parse_name(tokens)?))
}

fn parse_var(tokens: &mut Lexer) -> Result<Var, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();
    let var = parse_var_(tokens)?;
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(tokens.file_hash(), start_loc, end_loc, var))
}

/// A name beginning with an uppercase letter denotes a constant. Local
/// variables and parameters must not begin with an uppercase letter.
fn is_constant_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
}

/// Parse a variable that introduces a local binding (a `let`, parameter, or
/// unpack binding), which must not begin with an uppercase letter.
fn parse_binding_var(tokens: &mut Lexer) -> Result<Var, ParseError<Loc, anyhow::Error>> {
    let var = parse_var(tokens)?;
    if is_constant_name(var.value.0.as_str()) {
        return Err(ParseError::InvalidToken {
            location: var.loc,
            message: "local and parameter names must not begin with an uppercase letter \
                      (that is reserved for constants)"
                .to_string(),
        });
    }
    Ok(var)
}

// Field: Field = {
//     <n:Name> =>? parse_field(n),
// };

fn parse_field(tokens: &mut Lexer) -> Result<Field, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();
    let f = Field_(parse_name(tokens)?);
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(tokens.file_hash(), start_loc, end_loc, f))
}

/// field-ident: name-and-type-actuals '::' field
fn parse_field_ident(tokens: &mut Lexer) -> Result<FieldIdent, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();
    let (name, type_actuals) = parse_name_and_type_actuals(tokens)?;
    consume_token(tokens, Tok::ColonColon)?;
    let field = parse_field(tokens)?;
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(
        tokens.file_hash(),
        start_loc,
        end_loc,
        FieldIdent_ {
            struct_name: DatatypeName(name),
            type_actuals,
            field,
        },
    ))
}

// CopyableVal: CopyableVal = {
//     AccountAddress => CopyableVal::Address(<>),
//     "true" => CopyableVal::Bool(true),
//     "false" => CopyableVal::Bool(false),
//     <i: U64> => CopyableVal::U64(i),
//     <buf: ByteArray> => CopyableVal::ByteArray(buf),
// }

fn parse_copyable_val(tokens: &mut Lexer) -> Result<CopyableVal, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();
    let val = match tokens.peek() {
        Tok::AccountAddressValue => {
            let addr = parse_account_address(tokens)?;
            CopyableVal_::Address(addr)
        }
        Tok::True => {
            tokens.advance()?;
            CopyableVal_::Bool(true)
        }
        Tok::False => {
            tokens.advance()?;
            CopyableVal_::Bool(false)
        }
        Tok::U8Value => {
            let mut s = tokens.content();
            if s.ends_with("u8") {
                s = &s[..s.len() - 2]
            }
            let i = u8::from_str(s).unwrap();
            tokens.advance()?;
            CopyableVal_::U8(i)
        }
        Tok::U16Value => {
            let mut s = tokens.content();
            if s.ends_with("u16") {
                s = &s[..s.len() - 3]
            }
            let i = u16::from_str(s).unwrap();
            tokens.advance()?;
            CopyableVal_::U16(i)
        }
        Tok::U32Value => {
            let mut s = tokens.content();
            if s.ends_with("u32") {
                s = &s[..s.len() - 3]
            }
            let i = u32::from_str(s).unwrap();
            tokens.advance()?;
            CopyableVal_::U32(i)
        }
        Tok::U64Value => {
            let mut s = tokens.content();
            if s.ends_with("u64") {
                s = &s[..s.len() - 3]
            }
            let i = u64::from_str(s).unwrap();
            tokens.advance()?;
            CopyableVal_::U64(i)
        }
        Tok::U128Value => {
            let mut s = tokens.content();
            if s.ends_with("u128") {
                s = &s[..s.len() - 4]
            }
            let i = u128::from_str(s).unwrap();
            tokens.advance()?;
            CopyableVal_::U128(i)
        }
        Tok::U256Value => {
            let mut s = tokens.content();
            if s.ends_with("256") {
                s = &s[..s.len() - 4]
            }
            let i = u256::U256::from_str(s).unwrap();
            tokens.advance()?;
            CopyableVal_::U256(i)
        }
        Tok::I8Value => {
            let mut s = tokens.content();
            if s.ends_with("i8") {
                s = &s[..s.len() - 2]
            }
            let i = i8::from_str(s).unwrap();
            tokens.advance()?;
            CopyableVal_::I8(i)
        }
        Tok::I16Value => {
            let mut s = tokens.content();
            if s.ends_with("i16") {
                s = &s[..s.len() - 3]
            }
            let i = i16::from_str(s).unwrap();
            tokens.advance()?;
            CopyableVal_::I16(i)
        }
        Tok::I32Value => {
            let mut s = tokens.content();
            if s.ends_with("i32") {
                s = &s[..s.len() - 3]
            }
            let i = i32::from_str(s).unwrap();
            tokens.advance()?;
            CopyableVal_::I32(i)
        }
        Tok::I64Value => {
            let mut s = tokens.content();
            if s.ends_with("i64") {
                s = &s[..s.len() - 3]
            }
            let i = i64::from_str(s).unwrap();
            tokens.advance()?;
            CopyableVal_::I64(i)
        }
        Tok::I128Value => {
            let mut s = tokens.content();
            if s.ends_with("i128") {
                s = &s[..s.len() - 4]
            }
            let i = i128::from_str(s).unwrap();
            tokens.advance()?;
            CopyableVal_::I128(i)
        }
        Tok::I256Value => {
            let mut s = tokens.content();
            if s.ends_with("i256") {
                s = &s[..s.len() - 4]
            }
            let i = i256::I256::from_str(s).unwrap();
            tokens.advance()?;
            CopyableVal_::I256(i)
        }
        Tok::ByteArrayValue => {
            let s = tokens.content();
            let buf = hex::decode(&s[2..s.len() - 1]).unwrap_or_else(|_| {
                // The lexer guarantees this, but tracking this knowledge all the way to here is tedious
                unreachable!("The string {:?} is not a valid hex-encoded byte array", s)
            });
            tokens.advance()?;
            CopyableVal_::ByteArray(buf)
        }
        t => {
            return Err(ParseError::InvalidToken {
                location: current_token_loc(tokens),
                message: format!("unrecognized token kind {:?}", t),
            });
        }
    };
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(tokens.file_hash(), start_loc, end_loc, val))
}

// Get the precedence of a binary operator. The minimum precedence value
// is 1, and larger values have higher precedence. For tokens that are not
// binary operators, this returns a value of zero so that they will be
// below the minimum value and will mark the end of the binary expression
// for the code in parse_rhs_of_binary_exp.
// Precedences are not sequential to make it easier to add new binops without
// renumbering everything.
fn get_precedence(token: Tok) -> u32 {
    match token {
        // Reserved minimum precedence value is 1 (specified in parse_exp_)
        // TODO
        // Tok::EqualEqualGreater may not work right,
        // since parse_spec_exp calls parse_rhs_of_spec_exp
        // with min_prec = 1.  So parse_spec_expr will stop parsing instead of reading ==>
        Tok::EqualEqualGreater => 1,
        Tok::PipePipe => 5,
        Tok::AmpAmp => 10,
        Tok::EqualEqual => 15,
        Tok::ExclaimEqual => 15,
        Tok::Less => 15,
        Tok::Greater => 15,
        Tok::LessEqual => 15,
        Tok::GreaterEqual => 15,
        Tok::Pipe => 25,
        Tok::Caret => 30,
        Tok::Amp => 35,
        Tok::LessLess => 40,
        Tok::GreaterGreater => 40,
        Tok::Plus => 45,
        Tok::Minus => 45,
        Tok::Star => 50,
        Tok::Slash => 50,
        Tok::Percent => 50,
        _ => 0, // anything else is not a binary operator
    }
}

fn parse_exp(tokens: &mut Lexer) -> Result<Exp, ParseError<Loc, anyhow::Error>> {
    let lhs = parse_unary_exp(tokens)?;
    parse_rhs_of_binary_exp(tokens, lhs, /* min_prec */ 1)
}

fn parse_rhs_of_binary_exp(
    tokens: &mut Lexer,
    lhs: Exp,
    min_prec: u32,
) -> Result<Exp, ParseError<Loc, anyhow::Error>> {
    let mut result = lhs;
    let mut next_tok_prec = get_precedence(tokens.peek());

    // Continue parsing binary expressions as long as they have they
    // specified minimum precedence.
    while next_tok_prec >= min_prec {
        let op_token = tokens.peek();
        tokens.advance()?;

        let mut rhs = parse_unary_exp(tokens)?;

        // If the next token is another binary operator with a higher
        // precedence, then recursively parse that expression as the RHS.
        let this_prec = next_tok_prec;
        next_tok_prec = get_precedence(tokens.peek());
        if this_prec < next_tok_prec {
            rhs = parse_rhs_of_binary_exp(tokens, rhs, this_prec + 1)?;
            next_tok_prec = get_precedence(tokens.peek());
        }

        let op = match op_token {
            Tok::EqualEqual => BinOp::Eq,
            Tok::ExclaimEqual => BinOp::Neq,
            Tok::Less => BinOp::Lt,
            Tok::Greater => BinOp::Gt,
            Tok::LessEqual => BinOp::Le,
            Tok::GreaterEqual => BinOp::Ge,
            Tok::PipePipe => BinOp::Or,
            Tok::AmpAmp => BinOp::And,
            Tok::Caret => BinOp::Xor,
            Tok::LessLess => BinOp::Shl,
            Tok::GreaterGreater => BinOp::Shr,
            Tok::Pipe => BinOp::BitOr,
            Tok::Amp => BinOp::BitAnd,
            Tok::Plus => BinOp::Add,
            Tok::Minus => BinOp::Sub,
            Tok::Star => BinOp::Mul,
            Tok::Slash => BinOp::Div,
            Tok::Percent => BinOp::Mod,
            _ => panic!("Unexpected token that is not a binary operator"),
        };
        let start_loc = result.loc.start();
        let end_loc = tokens.previous_end_loc();
        let e = Exp_::BinopExp(Box::new(result), op, Box::new(rhs));
        result = spanned(tokens.file_hash(), start_loc as usize, end_loc, e);
    }

    Ok(result)
}

// QualifiedFunctionName : FunctionCall = {
//     <f: Builtin> => FunctionCall::Builtin(f),
//     <m: Name> "::" <n: Name> <type_actuals: TypeActuals> =>? { ... }
// }

fn parse_qualified_function_name(
    tokens: &mut Lexer,
) -> Result<FunctionCall, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();
    let call = match tokens.peek() {
        Tok::VecLen
        | Tok::VecImmBorrow
        | Tok::VecMutBorrow
        | Tok::VecPushBack
        | Tok::VecPopBack
        | Tok::VecSwap
        | Tok::Freeze
        | Tok::ToU8
        | Tok::ToU16
        | Tok::ToU32
        | Tok::ToU64
        | Tok::ToU128
        | Tok::ToU256
        | Tok::ToI8
        | Tok::ToI16
        | Tok::ToI32
        | Tok::ToI64
        | Tok::ToI128
        | Tok::ToI256
        | Tok::Neg => {
            let f = parse_builtin(tokens)?;
            FunctionCall_::Builtin(f)
        }
        Tok::NameValue => {
            let module = ModuleName(parse_name(tokens)?);
            consume_token(tokens, Tok::ColonColon)?;
            let (name, type_actuals) = parse_name_and_type_actuals(tokens)?;
            FunctionCall_::ModuleFunctionCall {
                module,
                name: FunctionName(name),
                type_actuals,
            }
        }
        t => {
            return Err(ParseError::InvalidToken {
                location: current_token_loc(tokens),
                message: format!(
                    "unrecognized token kind for qualified function name {:?}",
                    t
                ),
            });
        }
    };
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(tokens.file_hash(), start_loc, end_loc, call))
}

// UnaryExp : Exp = {
//     "!" <e: Sp<UnaryExp>> => Exp::UnaryExp(UnaryOp::Not, Box::new(e)),
//     "*" <e: Sp<UnaryExp>> => Exp::Dereference(Box::new(e)),
//     "&mut " <e: Sp<UnaryExp>> "." <f: Field> => { ... },
//     "&" <e: Sp<UnaryExp>> "." <f: Field> => { ... },
//     CallOrTerm,
// }

fn parse_borrow_field_(
    tokens: &mut Lexer,
    mutable: bool,
) -> Result<Exp_, ParseError<Loc, anyhow::Error>> {
    // This could be either a field borrow (from UnaryExp) or
    // a borrow of a local variable (from Term). In the latter case,
    // only a simple name token is allowed, and it must not be
    // the start of a pack expression.
    let e = if tokens.peek() == Tok::NameValue {
        match tokens.lookahead()? {
            Tok::LBrace => {
                let start_loc = tokens.start_loc();
                let name = parse_name(tokens)?;
                let end_loc = tokens.previous_end_loc();
                let type_actuals: Vec<Type> = vec![];
                spanned(
                    tokens.file_hash(),
                    start_loc,
                    end_loc,
                    parse_pack_(tokens, name, type_actuals)?,
                )
            }
            // Module-qualified expression like `M::foo(...)` — parse as a
            // general expression so field borrow applies to the call result.
            Tok::ColonColon => parse_unary_exp(tokens)?,
            _ => {
                let var = parse_var(tokens)?;
                if is_constant_name(var.value.0.as_str()) {
                    return Err(ParseError::InvalidToken {
                        location: var.loc,
                        message: if mutable {
                            "constants cannot be mutably borrowed".to_string()
                        } else {
                            "borrowing constants is not yet supported".to_string()
                        },
                    });
                }
                return Ok(Exp_::BorrowLocal(mutable, var));
            }
        }
    } else {
        parse_unary_exp(tokens)?
    };
    consume_token(tokens, Tok::Period)?;
    let field = parse_field_ident(tokens)?;
    Ok(Exp_::Borrow {
        is_mutable: mutable,
        exp: Box::new(e),
        field,
    })
}

fn parse_unary_exp_(tokens: &mut Lexer) -> Result<Exp_, ParseError<Loc, anyhow::Error>> {
    match tokens.peek() {
        Tok::Exclaim => {
            tokens.advance()?;
            let e = parse_unary_exp(tokens)?;
            Ok(Exp_::UnaryExp(UnaryOp::Not, Box::new(e)))
        }
        Tok::Star => {
            tokens.advance()?;
            let e = parse_unary_exp(tokens)?;
            Ok(Exp_::Dereference(Box::new(e)))
        }
        Tok::AmpMut => {
            tokens.advance()?;
            parse_borrow_field_(tokens, true)
        }
        Tok::Amp => {
            tokens.advance()?;
            parse_borrow_field_(tokens, false)
        }
        _ => parse_call_or_term_(tokens),
    }
}

fn parse_unary_exp(tokens: &mut Lexer) -> Result<Exp, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();
    let e = parse_unary_exp_(tokens)?;
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(tokens.file_hash(), start_loc, end_loc, e))
}

// Call: Exp = {
//     <f: Sp<QualifiedFunctionName>> <exp: Sp<CallOrTerm>> => Exp::FunctionCall(f, Box::new(exp)),
// }

fn parse_call(
    tokens: &mut Lexer,
    f: FunctionCall,
    start_loc: usize,
) -> Result<Exp, ParseError<Loc, anyhow::Error>> {
    let exp = parse_call_or_term(tokens)?;
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(
        tokens.file_hash(),
        start_loc,
        end_loc,
        Exp_::FunctionCall(f, Box::new(exp)),
    ))
}

// CallOrTerm: Exp = {
//     <f: Sp<QualifiedFunctionName>> <exp: Sp<CallOrTerm>> => Exp::FunctionCall(f, Box::new(exp)),
//     Term,
// }

fn parse_call_or_term_(tokens: &mut Lexer) -> Result<Exp_, ParseError<Loc, anyhow::Error>> {
    // `vector<T; N>(args)` — vector pack expression.
    if is_vector_pack_unpack_prefix(tokens) {
        let (ty, n) = parse_vector_pack_prefix(tokens)?;
        let args = parse_call_or_term(tokens)?;
        return Ok(Exp_::VecPack(ty, n, Box::new(args)));
    }

    let is_module_call = tokens.peek() == Tok::NameValue && tokens.lookahead()? == Tok::ColonColon;
    if is_module_call {
        let f = parse_qualified_function_name(tokens)?;
        return if tokens.peek() == Tok::LBrace {
            let FunctionCall_::ModuleFunctionCall {
                module: ModuleName(enum_name),
                name: FunctionName(variant_name),
                type_actuals,
            } = f.value
            else {
                return Err(ParseError::InvalidToken {
                    location: f.loc,
                    message: "Invalid variant pack call".to_string(),
                });
            };
            parse_variant_pack_(tokens, enum_name, variant_name, type_actuals)
        } else {
            let exp = parse_call_or_term(tokens)?;
            Ok(Exp_::FunctionCall(f, Box::new(exp)))
        };
    }
    match tokens.peek() {
        Tok::Minus => {
            let start_loc = tokens.start_loc();
            tokens.advance()?;
            let end_loc = tokens.previous_end_loc();
            let f = spanned(
                tokens.file_hash(),
                start_loc,
                end_loc,
                FunctionCall_::Builtin(Builtin::Neg),
            );
            let exp = parse_call_or_term(tokens)?;
            Ok(Exp_::FunctionCall(f, Box::new(exp)))
        }
        Tok::VecLen
        | Tok::VecImmBorrow
        | Tok::VecMutBorrow
        | Tok::VecPushBack
        | Tok::VecPopBack
        | Tok::VecSwap
        | Tok::Freeze
        | Tok::ToU8
        | Tok::ToU16
        | Tok::ToU32
        | Tok::ToU64
        | Tok::ToU128
        | Tok::ToU256
        | Tok::ToI8
        | Tok::ToI16
        | Tok::ToI32
        | Tok::ToI64
        | Tok::ToI128
        | Tok::ToI256
        | Tok::Neg => {
            let f = parse_qualified_function_name(tokens)?;
            let exp = parse_call_or_term(tokens)?;
            Ok(Exp_::FunctionCall(f, Box::new(exp)))
        }
        _ => parse_term_(tokens),
    }
}

fn parse_call_or_term(tokens: &mut Lexer) -> Result<Exp, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();
    let v = parse_call_or_term_(tokens)?;
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(tokens.file_hash(), start_loc, end_loc, v))
}

// FieldExp: (Field_, Exp_) = {
//     <f: Sp<Field>> ":" <e: Sp<Exp>> => (f, e)
// }

fn parse_field_exp(tokens: &mut Lexer) -> Result<(Field, Exp), ParseError<Loc, anyhow::Error>> {
    let f = parse_field(tokens)?;
    consume_token(tokens, Tok::Colon)?;
    let e = parse_exp(tokens)?;
    Ok((f, e))
}

// Term: Exp = {
//     "move(" <v: Sp<Var>> ")" => Exp::Move(v),
//     "copy(" <v: Sp<Var>> ")" => Exp::Copy(v),
//     "&mut " <v: Sp<Var>> => Exp::BorrowLocal(true, v),
//     "&" <v: Sp<Var>> => Exp::BorrowLocal(false, v),
//     Sp<CopyableVal> => Exp::Value(<>),
//     <name_and_type_actuals: NameAndTypeActuals> "{" <fs:Comma<FieldExp>> "}" =>? { ... },
//     "(" <exps: Comma<Sp<Exp>>> ")" => Exp::ExprList(exps),
// }

fn parse_pack_(
    tokens: &mut Lexer,
    name: Symbol,
    type_actuals: Vec<Type>,
) -> Result<Exp_, ParseError<Loc, anyhow::Error>> {
    consume_token(tokens, Tok::LBrace)?;
    let fs = parse_comma_list(tokens, &[Tok::RBrace], parse_field_exp, true)?;
    consume_token(tokens, Tok::RBrace)?;
    Ok(Exp_::Pack(
        DatatypeName(name),
        type_actuals,
        fs.into_iter().collect::<Vec<_>>(),
    ))
}

fn parse_variant_pack_(
    tokens: &mut Lexer,
    enum_name: Symbol,
    variant_name: Symbol,
    type_actuals: Vec<Type>,
) -> Result<Exp_, ParseError<Loc, anyhow::Error>> {
    consume_token(tokens, Tok::LBrace)?;
    let fs = parse_comma_list(tokens, &[Tok::RBrace], parse_field_exp, true)?;
    consume_token(tokens, Tok::RBrace)?;
    Ok(Exp_::PackVariant(
        DatatypeName(enum_name),
        VariantName(variant_name),
        type_actuals,
        fs.into_iter().collect::<Vec<_>>(),
    ))
}

fn parse_term_(tokens: &mut Lexer) -> Result<Exp_, ParseError<Loc, anyhow::Error>> {
    match tokens.peek() {
        Tok::Move => {
            tokens.advance()?;
            let v = parse_var(tokens)?;
            consume_token(tokens, Tok::RParen)?;
            if is_constant_name(v.value.0.as_str()) {
                return Err(ParseError::InvalidToken {
                    location: v.loc,
                    message: "constants cannot be moved; use copy(...) to load a constant"
                        .to_string(),
                });
            }
            Ok(Exp_::Move(v))
        }
        Tok::Copy => {
            tokens.advance()?;
            let v = parse_var(tokens)?;
            consume_token(tokens, Tok::RParen)?;
            // `copy(C)` (uppercase) loads a named constant; `copy(c)` copies a local.
            Ok(if is_constant_name(v.value.0.as_str()) {
                Exp_::Constant(ConstantName(v.value.0))
            } else {
                Exp_::Copy(v)
            })
        }
        Tok::AmpMut => {
            tokens.advance()?;
            let v = parse_var(tokens)?;
            if is_constant_name(v.value.0.as_str()) {
                return Err(ParseError::InvalidToken {
                    location: v.loc,
                    message: "constants cannot be mutably borrowed".to_string(),
                });
            }
            Ok(Exp_::BorrowLocal(true, v))
        }
        Tok::Amp => {
            tokens.advance()?;
            let v = parse_var(tokens)?;
            if is_constant_name(v.value.0.as_str()) {
                return Err(ParseError::InvalidToken {
                    location: v.loc,
                    message: "borrowing constants is not yet supported".to_string(),
                });
            }
            Ok(Exp_::BorrowLocal(false, v))
        }
        Tok::AccountAddressValue
        | Tok::True
        | Tok::False
        | Tok::U8Value
        | Tok::U16Value
        | Tok::U32Value
        | Tok::U64Value
        | Tok::U128Value
        | Tok::U256Value
        | Tok::I8Value
        | Tok::I16Value
        | Tok::I32Value
        | Tok::I64Value
        | Tok::I128Value
        | Tok::I256Value
        | Tok::ByteArrayValue => Ok(Exp_::Value(parse_copyable_val(tokens)?)),
        Tok::NameValue | Tok::NameBeginTyValue => {
            let (name, type_actuals) = parse_name_and_type_actuals(tokens)?;
            parse_pack_(tokens, name, type_actuals)
        }
        Tok::LParen => {
            tokens.advance()?;
            let exps = parse_comma_list(tokens, &[Tok::RParen], parse_exp, true)?;
            consume_token(tokens, Tok::RParen)?;
            Ok(Exp_::ExprList(exps))
        }
        Tok::At => {
            tokens.advance()?;
            let address = parse_account_address(tokens)?;
            Ok(Exp_::address(address).value)
        }
        t => Err(ParseError::InvalidToken {
            location: current_token_loc(tokens),
            message: format!("unrecognized token kind for term {:?}", t),
        }),
    }
}

// QualifiedStructIdent : (QualifiedStructIdent, Vec<Type>) = {
//     <m: Name> "::" <n_and_tys: NameAndTypeActuals> =>? { ... }
// }

fn parse_qualified_struct_ident(
    tokens: &mut Lexer,
) -> Result<(QualifiedDatatypeIdent, Vec<Type>), ParseError<Loc, anyhow::Error>> {
    let m = ModuleName(parse_name(tokens)?);
    consume_token(tokens, Tok::ColonColon)?;
    let (n_sym, tys) = parse_name_and_type_actuals(tokens)?;
    Ok((QualifiedDatatypeIdent::new(m, DatatypeName(n_sym)), tys))
}

// ModuleName: ModuleName = {
//     <n: Name> =>? ModuleName::parse(n),
// }

fn parse_module_name(tokens: &mut Lexer) -> Result<ModuleName, ParseError<Loc, anyhow::Error>> {
    Ok(ModuleName(parse_name(tokens)?))
}

// Builtin: Builtin = {
//     "exists<" <name_and_type_actuals: NameAndTypeActuals> ">" =>? { ... },
//     "borrow_global<" <name_and_type_actuals: NameAndTypeActuals> ">" =>? { ... },
//     "borrow_global_mut<" <name_and_type_actuals: NameAndTypeActuals> ">" =>? { ... },
//     "move_to<" <name_and_type_actuals: NameAndTypeActuals> ">" =>? { ... },
//     "move_from<" <name_and_type_actuals: NameAndTypeActuals> ">" =>? { ... },
//     "vec_*<" <type_actuals: TypeActuals> ">" =>? { ... },
//     "freeze" => Builtin::Freeze,
// }
//
// VectorPack (expression):
//     "vector" "<" <ty: Type> ";" <n: U64> ">" <args: CallOrTerm>
//         => Exp_::VecPack(ty, n, args)
//
// VectorUnpack (statement):
//     "vector" "<" <ty: Type> ";" <n: U64> ">"
//         "(" <lvs: Comma<LValue>> ")" "=" <e: Exp> ";"
//         => Statement_::VecUnpack(ty, n, lvs, e)
//
// Pack and unpack share the prefix `vector<T; N>` and disambiguate by
// position: pack lives in expression position, unpack lives in statement
// position with `=`. See `parse_vector_pack_prefix`, the dispatch in
// `parse_call_or_term_`, and `parse_vector_unpack_statement` below.

fn parse_u64_literal(tokens: &mut Lexer) -> Result<u64, ParseError<Loc, anyhow::Error>> {
    if tokens.peek() != Tok::U64Value {
        return Err(ParseError::InvalidToken {
            location: current_token_loc(tokens),
            message: "expected unsigned integer literal".to_string(),
        });
    }
    let mut s = tokens.content();
    if s.ends_with("u64") {
        s = &s[..s.len() - 3];
    }
    let n = u64::from_str(s).map_err(|_| ParseError::InvalidToken {
        location: current_token_loc(tokens),
        message: format!("invalid u64 literal: {}", s),
    })?;
    tokens.advance()?;
    Ok(n)
}

// Returns true when the upcoming tokens are the prefix of a vector pack or
// unpack form: `vector<` (a `NameBeginTyValue` whose content is `"vector<"`).
// Used to dispatch in expression and statement positions before committing
// to parsing.
fn is_vector_pack_unpack_prefix(tokens: &Lexer) -> bool {
    tokens.peek() == Tok::NameBeginTyValue && tokens.content() == "vector<"
}

// Parses `vector < <Type> ; <U64> >`, returning (element type, arity).
// Caller has confirmed via `is_vector_pack_unpack_prefix` that the upcoming
// tokens are `vector<...`.
fn parse_vector_pack_prefix(
    tokens: &mut Lexer,
) -> Result<(Type, u64), ParseError<Loc, anyhow::Error>> {
    debug_assert!(is_vector_pack_unpack_prefix(tokens));
    tokens.advance()?; // consume `vector<` (a single NameBeginTyValue token)
    let ty = parse_type(tokens)?;
    consume_token(tokens, Tok::Semicolon)?;
    let arity = parse_u64_literal(tokens)?;
    adjust_token(tokens, &[Tok::Greater])?;
    consume_token(tokens, Tok::Greater)?;
    Ok((ty, arity))
}

fn parse_builtin(tokens: &mut Lexer) -> Result<Builtin, ParseError<Loc, anyhow::Error>> {
    match tokens.peek() {
        Tok::VecLen => {
            tokens.advance()?;
            let type_actuals = parse_type_actuals(tokens)?;
            Ok(Builtin::VecLen(type_actuals))
        }
        Tok::VecImmBorrow => {
            tokens.advance()?;
            let type_actuals = parse_type_actuals(tokens)?;
            Ok(Builtin::VecImmBorrow(type_actuals))
        }
        Tok::VecMutBorrow => {
            tokens.advance()?;
            let type_actuals = parse_type_actuals(tokens)?;
            Ok(Builtin::VecMutBorrow(type_actuals))
        }
        Tok::VecPushBack => {
            tokens.advance()?;
            let type_actuals = parse_type_actuals(tokens)?;
            Ok(Builtin::VecPushBack(type_actuals))
        }
        Tok::VecPopBack => {
            tokens.advance()?;
            let type_actuals = parse_type_actuals(tokens)?;
            Ok(Builtin::VecPopBack(type_actuals))
        }
        Tok::VecSwap => {
            tokens.advance()?;
            let type_actuals = parse_type_actuals(tokens)?;
            Ok(Builtin::VecSwap(type_actuals))
        }
        Tok::Freeze => {
            tokens.advance()?;
            Ok(Builtin::Freeze)
        }
        Tok::ToU8 => {
            tokens.advance()?;
            Ok(Builtin::ToU8)
        }
        Tok::ToU16 => {
            tokens.advance()?;
            Ok(Builtin::ToU16)
        }
        Tok::ToU32 => {
            tokens.advance()?;
            Ok(Builtin::ToU32)
        }
        Tok::ToU64 => {
            tokens.advance()?;
            Ok(Builtin::ToU64)
        }
        Tok::ToU128 => {
            tokens.advance()?;
            Ok(Builtin::ToU128)
        }
        Tok::ToU256 => {
            tokens.advance()?;
            Ok(Builtin::ToU256)
        }
        Tok::ToI8 => {
            tokens.advance()?;
            Ok(Builtin::ToI8)
        }
        Tok::ToI16 => {
            tokens.advance()?;
            Ok(Builtin::ToI16)
        }
        Tok::ToI32 => {
            tokens.advance()?;
            Ok(Builtin::ToI32)
        }
        Tok::ToI64 => {
            tokens.advance()?;
            Ok(Builtin::ToI64)
        }
        Tok::ToI128 => {
            tokens.advance()?;
            Ok(Builtin::ToI128)
        }
        Tok::ToI256 => {
            tokens.advance()?;
            Ok(Builtin::ToI256)
        }
        Tok::Neg => {
            tokens.advance()?;
            Ok(Builtin::Neg)
        }
        t => Err(ParseError::InvalidToken {
            location: current_token_loc(tokens),
            message: format!("unrecognized token kind for builtin {:?}", t),
        }),
    }
}

// LValue: LValue = {
//     <l:Sp<Var>> => LValue::Var(l),
//     "*" <e: Sp<Exp>> => LValue::Mutate(e),
//     "_" => LValue::Pop,
// }

fn parse_lvalue_(tokens: &mut Lexer) -> Result<LValue_, ParseError<Loc, anyhow::Error>> {
    match tokens.peek() {
        Tok::NameValue => {
            let l = parse_var(tokens)?;
            if is_constant_name(l.value.0.as_str()) {
                return Err(ParseError::InvalidToken {
                    location: l.loc,
                    message: "cannot assign to a constant".to_string(),
                });
            }
            Ok(LValue_::Var(l))
        }
        Tok::Star => {
            tokens.advance()?;
            let e = parse_exp(tokens)?;
            Ok(LValue_::Mutate(e))
        }
        Tok::Underscore => {
            tokens.advance()?;
            Ok(LValue_::Pop)
        }
        t => Err(ParseError::InvalidToken {
            location: current_token_loc(tokens),
            message: format!("unrecognized token kind for lvalue {:?}", t),
        }),
    }
}

fn parse_lvalue(tokens: &mut Lexer) -> Result<LValue, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();
    let lv = parse_lvalue_(tokens)?;
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(tokens.file_hash(), start_loc, end_loc, lv))
}

// FieldBindings: (Field_, Var_) = {
//     <f: Sp<Field>> ":" <v: Sp<Var>> => (f, v),
//     <f: Sp<Field>> => { ... }
// }

fn parse_field_bindings(
    tokens: &mut Lexer,
) -> Result<(Field, Var), ParseError<Loc, anyhow::Error>> {
    let f = parse_field(tokens)?;
    if tokens.peek() == Tok::Colon {
        tokens.advance()?; // consume the colon
        let v = parse_binding_var(tokens)?;
        Ok((f, v))
    } else {
        Ok((
            f.clone(),
            Spanned {
                loc: f.loc,
                value: Var_(f.value.0),
            },
        ))
    }
}

// pub Cmd : Cmd = {
//     <lvalues: Comma<Sp<LValue>>> "=" <e: Sp<Exp>> => Cmd::Assign(lvalues, e),
//     <name_and_type_actuals: NameAndTypeActuals> "{" <bindings: Comma<FieldBindings>> "}" "=" <e: Sp<Exp>> =>? { ... },
//     "abort" <err: Sp<Exp>?> => { ... },
//     "return" <v: Comma<Sp<Exp>>> => Cmd::Return(Box::new(Spanned::unsafe_no_loc(Exp::ExprList(v)))),
//     "continue" => Cmd::Continue,
//     "break" => Cmd::Break,
//     <Sp<Call>> => Cmd::Exp(Box::new(<>)),
//     "(" <Comma<Sp<Exp>>> ")" => Cmd::Exp(Box::new(Spanned::unsafe_no_loc(Exp::ExprList(<>)))),
// }

fn parse_assign_(tokens: &mut Lexer) -> Result<Statement_, ParseError<Loc, anyhow::Error>> {
    let lvalues = parse_comma_list(tokens, &[Tok::Equal], parse_lvalue, false)?;
    if lvalues.is_empty() {
        return Err(ParseError::InvalidToken {
            location: current_token_loc(tokens),
            message: "could not parse lvalues in assignment".to_string(),
        });
    }
    consume_token(tokens, Tok::Equal)?;
    let e = parse_exp(tokens)?;
    Ok(Statement_::Assign(lvalues, e))
}

// `vector<T; N>(lvalues) = expr;` — vector unpack statement form. Mirrors
// the shape of struct unpack `Foo<T> { f: var } = expr` (see `parse_unpack_`):
// same prefix `vector<T; N>` lives in pack/expression position too, but here
// the parens hold LValues (var / `_` / `*ref`) and the bracket count = arity.
fn parse_vector_unpack_statement(
    tokens: &mut Lexer,
) -> Result<Statement_, ParseError<Loc, anyhow::Error>> {
    let (ty, n) = parse_vector_pack_prefix(tokens)?;
    consume_token(tokens, Tok::LParen)?;
    let lparen_end = tokens.previous_end_loc();
    let lvalues = parse_comma_list(tokens, &[Tok::RParen], parse_lvalue, true)?;
    consume_token(tokens, Tok::RParen)?;

    if lvalues.len() as u64 != n {
        return Err(ParseError::InvalidToken {
            location: make_loc(tokens.file_hash(), lparen_end, tokens.previous_end_loc()),
            message: format!(
                "vector unpack arity mismatch: expected {n} lvalues, got {}",
                lvalues.len()
            ),
        });
    }
    consume_token(tokens, Tok::Equal)?;
    let rhs = parse_exp(tokens)?;
    Ok(Statement_::VecUnpack(ty, n, lvalues, Box::new(rhs)))
}

fn parse_unpack_(
    tokens: &mut Lexer,
    name: Symbol,
    type_actuals: Vec<Type>,
) -> Result<Statement_, ParseError<Loc, anyhow::Error>> {
    consume_token(tokens, Tok::LBrace)?;
    let bindings = parse_comma_list(tokens, &[Tok::RBrace], parse_field_bindings, true)?;
    consume_token(tokens, Tok::RBrace)?;
    consume_token(tokens, Tok::Equal)?;
    let e = parse_exp(tokens)?;
    Ok(Statement_::Unpack(
        DatatypeName(name),
        type_actuals,
        bindings.into_iter().collect(),
        Box::new(e),
    ))
}

// <enum>.<variant>("<" <type_actuals> ">")? { <bindings> } (&|&mut)? = <exp>
fn parse_variant_unpack_(
    tokens: &mut Lexer,
    enum_name: Symbol,
    variant_name: Symbol,
    type_actuals: Vec<Type>,
    unpack_type: UnpackType,
) -> Result<Statement_, ParseError<Loc, anyhow::Error>> {
    consume_token(tokens, Tok::LBrace)?;
    let bindings = parse_comma_list(tokens, &[Tok::RBrace], parse_field_bindings, true)?;
    consume_token(tokens, Tok::RBrace)?;
    consume_token(tokens, Tok::Equal)?;
    let e = parse_exp(tokens)?;
    Ok(Statement_::UnpackVariant(
        DatatypeName(enum_name),
        VariantName(variant_name),
        type_actuals,
        bindings.into_iter().collect(),
        Box::new(e),
        unpack_type,
    ))
}

// variant_switch <enum_name> e { (<variant_name> => <lbl>)* }
fn parse_variant_switch_(tokens: &mut Lexer) -> Result<Statement_, ParseError<Loc, anyhow::Error>> {
    let name = parse_name(tokens)?;
    let e = parse_exp(tokens)?;
    consume_token(tokens, Tok::LBrace)?;
    let lbls = parse_comma_list(tokens, &[Tok::RBrace], parse_variant_switch_arm, true)?;
    consume_token(tokens, Tok::RBrace)?;
    Ok(Statement_::VariantSwitch(
        DatatypeName(name),
        lbls,
        Box::new(e),
    ))
}

// <variant_name> : <lbl>
fn parse_variant_switch_arm(
    tokens: &mut Lexer,
) -> Result<(VariantName, BlockLabel), ParseError<Loc, anyhow::Error>> {
    let v = parse_name(tokens)?;
    consume_token(tokens, Tok::Colon)?;
    let lbl = parse_label(tokens)?;
    Ok((VariantName(v), lbl))
}

/// Parses a statement.
fn parse_statement_(tokens: &mut Lexer) -> Result<Statement_, ParseError<Loc, anyhow::Error>> {
    match tokens.peek() {
        Tok::Abort => {
            tokens.advance()?;
            let val = if tokens.peek() == Tok::Semicolon {
                None
            } else {
                Some(Box::new(parse_exp(tokens)?))
            };
            Ok(Statement_::Abort(val))
        }
        Tok::Assert => {
            tokens.advance()?;
            let e = parse_exp(tokens)?;
            consume_token(tokens, Tok::Comma)?;
            let err = parse_exp(tokens)?;
            consume_token(tokens, Tok::RParen)?;
            let cond = {
                let loc = e.loc;
                sp(loc, Exp_::UnaryExp(UnaryOp::Not, Box::new(e)))
            };
            Ok(Statement_::Assert(Box::new(cond), Box::new(err)))
        }
        Tok::Jump => {
            consume_token(tokens, Tok::Jump)?;
            Ok(Statement_::Jump(parse_label(tokens)?))
        }
        Tok::JumpIf => {
            consume_token(tokens, Tok::JumpIf)?;
            consume_token(tokens, Tok::LParen)?;
            let cond = parse_exp(tokens)?;
            consume_token(tokens, Tok::RParen)?;
            Ok(Statement_::JumpIf(Box::new(cond), parse_label(tokens)?))
        }
        Tok::JumpIfFalse => {
            consume_token(tokens, Tok::JumpIfFalse)?;
            consume_token(tokens, Tok::LParen)?;
            let cond = parse_exp(tokens)?;
            consume_token(tokens, Tok::RParen)?;
            Ok(Statement_::JumpIfFalse(
                Box::new(cond),
                parse_label(tokens)?,
            ))
        }
        Tok::NameValue => {
            // This could be: an LValue for an assignment, a NameAndTypeActuals
            // (with no type_actuals) for an unpack, or a module-qualified
            // function call / variant unpack of the form `M::foo(...)` /
            // `M::Variant { ... } = e`. Vector unpack `vector<T; N>(lvs) = e`
            // is dispatched via the `Tok::NameBeginTyValue` arm below.
            match tokens.lookahead()? {
                Tok::LBrace => {
                    let name = parse_name(tokens)?;
                    parse_unpack_(tokens, name, vec![])
                }
                Tok::ColonColon => {
                    let start_loc = tokens.start_loc();
                    let f = parse_qualified_function_name(tokens)?;
                    if tokens.peek() == Tok::LBrace {
                        let FunctionCall_::ModuleFunctionCall {
                            module: ModuleName(enum_name),
                            name: FunctionName(variant_name),
                            type_actuals,
                        } = f.value
                        else {
                            return Err(ParseError::InvalidToken {
                                location: f.loc,
                                message: "Invalid variant unpack call".to_string(),
                            });
                        };
                        parse_variant_unpack_(
                            tokens,
                            enum_name,
                            variant_name,
                            type_actuals,
                            UnpackType::ByValue,
                        )
                    } else {
                        Ok(Statement_::Exp(Box::new(parse_call(tokens, f, start_loc)?)))
                    }
                }
                _ => parse_assign_(tokens),
            }
        }
        Tok::Return => {
            tokens.advance()?;
            let start = tokens.start_loc();
            let v = parse_comma_list(tokens, &[Tok::Semicolon], parse_exp, true)?;
            let end = tokens.start_loc();
            Ok(Statement_::Return(Box::new(spanned(
                tokens.file_hash(),
                start,
                end,
                Exp_::ExprList(v),
            ))))
        }
        Tok::Star | Tok::Underscore => parse_assign_(tokens),
        Tok::NameBeginTyValue => {
            // `vector<T; N>(lvs) = e;` — vector unpack statement form.
            // Distinguished from struct unpack `Foo<T> { f: x } = e;` by the
            // `vector<` content of the lex token.
            if is_vector_pack_unpack_prefix(tokens) {
                return parse_vector_unpack_statement(tokens);
            }
            let (name, tys) = parse_name_and_type_actuals(tokens)?;
            parse_unpack_(tokens, name, tys)
        }
        Tok::VariantSwitch => {
            consume_token(tokens, Tok::VariantSwitch)?;
            parse_variant_switch_(tokens)
        }
        Tok::VecLen
        | Tok::VecImmBorrow
        | Tok::VecMutBorrow
        | Tok::VecPushBack
        | Tok::VecPopBack
        | Tok::VecSwap
        | Tok::Freeze
        | Tok::ToU8
        | Tok::ToU16
        | Tok::ToU32
        | Tok::ToU64
        | Tok::ToU128
        | Tok::ToU256
        | Tok::ToI8
        | Tok::ToI16
        | Tok::ToI32
        | Tok::ToI64
        | Tok::ToI128
        | Tok::ToI256
        | Tok::Neg => {
            let start_loc = tokens.start_loc();
            let f = parse_qualified_function_name(tokens)?;
            Ok(Statement_::Exp(Box::new(parse_call(tokens, f, start_loc)?)))
        }
        x @ (Tok::Amp | Tok::AmpMut) => {
            let start_loc = current_token_loc(tokens);
            tokens.advance()?;
            let f = parse_qualified_function_name(tokens)?;
            if tokens.peek() == Tok::LBrace {
                let FunctionCall_::ModuleFunctionCall {
                    module: ModuleName(enum_name),
                    name: FunctionName(variant_name),
                    type_actuals,
                } = f.value
                else {
                    return Err(ParseError::InvalidToken {
                        location: f.loc,
                        message: "Invalid variant unpack call".to_string(),
                    });
                };
                let unpack_type = match x {
                    Tok::Amp => UnpackType::ByImmRef,
                    Tok::AmpMut => UnpackType::ByMutRef,
                    _ => unreachable!(),
                };
                parse_variant_unpack_(tokens, enum_name, variant_name, type_actuals, unpack_type)
            } else {
                Err(ParseError::InvalidToken {
                    location: start_loc,
                    message: format!("invalid token kind for statement {:?}", x),
                })
            }
        }
        Tok::LParen => {
            tokens.advance()?;
            let start = tokens.start_loc();
            let v = parse_comma_list(tokens, &[Tok::RParen], parse_exp, true)?;
            consume_token(tokens, Tok::RParen)?;
            let end = tokens.start_loc();
            Ok(Statement_::Exp(Box::new(spanned(
                tokens.file_hash(),
                start,
                end,
                Exp_::ExprList(v),
            ))))
        }
        t => Err(ParseError::InvalidToken {
            location: current_token_loc(tokens),
            message: format!("invalid token kind for statement {:?}", t),
        }),
    }
}

/// Parses a statement with its location.
fn parse_statement(tokens: &mut Lexer) -> Result<Statement, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();
    let c = parse_statement_(tokens)?;
    let end_loc = tokens.previous_end_loc();
    let cmd = spanned(tokens.file_hash(), start_loc, end_loc, c);
    consume_token(tokens, Tok::Semicolon)?;
    Ok(cmd)
}

/// Parses a label declaration for a block, e.g.: `label b0:`.
fn parse_block_label(tokens: &mut Lexer) -> Result<BlockLabel, ParseError<Loc, anyhow::Error>> {
    consume_token(tokens, Tok::Label)?;
    let label = parse_label(tokens)?;
    consume_token(tokens, Tok::Colon)?;
    Ok(label)
}

/// Parses a label identifier, e.g.: the `b0` in the statement `jump b0;`.
fn parse_label(tokens: &mut Lexer) -> Result<BlockLabel, ParseError<Loc, anyhow::Error>> {
    let start = tokens.start_loc();
    let name = parse_name(tokens)?;
    let end = tokens.previous_end_loc();
    Ok(spanned(tokens.file_hash(), start, end, BlockLabel_(name)))
}

/// Parses a sequence of blocks, such as would appear within the `{` and `}` delimiters of a
/// function body.
fn parse_blocks(tokens: &mut Lexer) -> Result<Vec<Block>, ParseError<Loc, anyhow::Error>> {
    let mut blocks = vec![];
    while tokens.peek() != Tok::RBrace {
        blocks.push(parse_block(tokens)?);
    }
    Ok(blocks)
}

/// Parses a block: its block label `label b:`, and a sequence of 0 or more statements.
fn parse_block(tokens: &mut Lexer) -> Result<Block, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();
    let label = parse_block_label(tokens)?;
    let mut statements = vec![];
    while !matches!(tokens.peek(), Tok::Label | Tok::RBrace) {
        statements.push(parse_statement(tokens)?);
    }
    Ok(spanned(
        tokens.file_hash(),
        start_loc,
        tokens.previous_end_loc(),
        Block_::new(label, statements),
    ))
}

// Declaration: (Var_, Type) = {
//   "let" <v: Sp<Var>> ":" <t: Type> ";" => (v, t),
// }

fn parse_declaration(tokens: &mut Lexer) -> Result<(Var, Type), ParseError<Loc, anyhow::Error>> {
    consume_token(tokens, Tok::Let)?;
    let v = parse_binding_var(tokens)?;
    consume_token(tokens, Tok::Colon)?;
    let t = parse_type(tokens)?;
    consume_token(tokens, Tok::Semicolon)?;
    Ok((v, t))
}

// Declarations: Vec<(Var_, Type)> = {
//     <Declaration*>
// }

fn parse_declarations(
    tokens: &mut Lexer,
) -> Result<Vec<(Var, Type)>, ParseError<Loc, anyhow::Error>> {
    let mut decls: Vec<(Var, Type)> = vec![];
    // Declarations always begin with the "let" token so continue parsing
    // them until we hit something else.
    while tokens.peek() == Tok::Let {
        decls.push(parse_declaration(tokens)?);
    }
    Ok(decls)
}

// FunctionBlock: (Vec<(Var_, Type)>, Block) = {
//     "{" <locals: Declarations> <stmts: Statements> "}" => (locals, Block::new(stmts))
// }

fn parse_function_block_(
    tokens: &mut Lexer,
) -> Result<(Vec<(Var, Type)>, Vec<Block>), ParseError<Loc, anyhow::Error>> {
    consume_token(tokens, Tok::LBrace)?;
    let locals = parse_declarations(tokens)?;
    let statements = parse_blocks(tokens)?;
    consume_token(tokens, Tok::RBrace)?;
    Ok((locals, statements))
}

fn token_to_ability(token: Tok, contents: &str) -> Option<Ability> {
    match (token, contents) {
        (Tok::Copy, _) => Some(Ability::Copy),
        (Tok::NameValue, Ability::DROP) => Some(Ability::Drop),
        (Tok::NameValue, Ability::STORE) => Some(Ability::Store),
        (Tok::NameValue, Ability::KEY) => Some(Ability::Key),
        _ => None,
    }
}

// Ability: Ability = {
//     "copy" => Ability::Copy,
//     "drop" => Ability::Drop,
//     "store" => Ability::Store,
//     "key" => Ability::Key,
// }
fn parse_ability(tokens: &mut Lexer) -> Result<(Ability, Loc), ParseError<Loc, anyhow::Error>> {
    let a = match token_to_ability(tokens.peek(), tokens.content()) {
        Some(a) => (a, current_token_loc(tokens)),
        None => {
            return Err(ParseError::InvalidToken {
                location: current_token_loc(tokens),
                message: "could not parse ability".to_string(),
            });
        }
    };
    tokens.advance()?;
    Ok(a)
}

// Type: Type = {
//     "address" => Type::Address,
//     "signer" => Type::Signer,
//     "u64" => Type::U64,
//     "bool" => Type::Bool,
//     "bytearray" => Type::ByteArray,
//     <s: QualifiedStructIdent> <tys: TypeActuals> => Type::Struct(s, tys),
//     "&" <t: Type> => Type::Reference(false, Box::new(t)),
//     "&mut " <t: Type> => Type::Reference(true, Box::new(t)),
//     <n: Name> =>? Ok(Type::TypeParameter(TypeVar::parse(n)?)),
// }

fn parse_type(tokens: &mut Lexer) -> Result<Type, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();
    let t = match tokens.peek() {
        Tok::NameValue if matches!(tokens.content(), "address") => {
            tokens.advance()?;
            Type_::Address
        }
        Tok::NameValue if matches!(tokens.content(), "u8") => {
            tokens.advance()?;
            Type_::U8
        }
        Tok::NameValue if matches!(tokens.content(), "u16") => {
            tokens.advance()?;
            Type_::U16
        }
        Tok::NameValue if matches!(tokens.content(), "u32") => {
            tokens.advance()?;
            Type_::U32
        }
        Tok::NameValue if matches!(tokens.content(), "u64") => {
            tokens.advance()?;
            Type_::U64
        }
        Tok::NameValue if matches!(tokens.content(), "u128") => {
            tokens.advance()?;
            Type_::U128
        }
        Tok::NameValue if matches!(tokens.content(), "u256") => {
            tokens.advance()?;
            Type_::U256
        }
        Tok::NameValue if matches!(tokens.content(), "i8") => {
            tokens.advance()?;
            Type_::I8
        }
        Tok::NameValue if matches!(tokens.content(), "i16") => {
            tokens.advance()?;
            Type_::I16
        }
        Tok::NameValue if matches!(tokens.content(), "i32") => {
            tokens.advance()?;
            Type_::I32
        }
        Tok::NameValue if matches!(tokens.content(), "i64") => {
            tokens.advance()?;
            Type_::I64
        }
        Tok::NameValue if matches!(tokens.content(), "i128") => {
            tokens.advance()?;
            Type_::I128
        }
        Tok::NameValue if matches!(tokens.content(), "i256") => {
            tokens.advance()?;
            Type_::I256
        }
        Tok::NameValue if matches!(tokens.content(), "bool") => {
            tokens.advance()?;
            Type_::Bool
        }
        Tok::NameValue if matches!(tokens.content(), "signer") => {
            tokens.advance()?;
            Type_::Signer
        }
        Tok::NameBeginTyValue if matches!(tokens.content(), "vector<") => {
            tokens.advance()?;
            let ty = parse_type(tokens)?;
            adjust_token(tokens, &[Tok::Greater])?;
            consume_token(tokens, Tok::Greater)?;
            Type_::Vector(Box::new(ty))
        }
        Tok::Amp => {
            tokens.advance()?;
            Type_::Reference(false, Box::new(parse_type(tokens)?))
        }
        Tok::AmpMut => {
            tokens.advance()?;
            Type_::Reference(true, Box::new(parse_type(tokens)?))
        }
        Tok::NameValue if tokens.lookahead()? == Tok::ColonColon => {
            let (s, tys) = parse_qualified_struct_ident(tokens)?;
            Type_::Datatype(s, tys)
        }
        Tok::NameValue => Type_::TypeParameter(TypeVar_(parse_name(tokens)?)),
        t => {
            return Err(ParseError::InvalidToken {
                location: current_token_loc(tokens),
                message: format!("invalid token kind for type {:?}", t),
            });
        }
    };
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(tokens.file_hash(), start_loc, end_loc, t))
}

// TypeVar: TypeVar = {
//     <n: Name> =>? TypeVar::parse(n),
// }
// TypeVar_ = Sp<TypeVar>;

fn parse_type_var(tokens: &mut Lexer) -> Result<TypeVar, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();
    let type_var = TypeVar_(parse_name(tokens)?);
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(tokens.file_hash(), start_loc, end_loc, type_var))
}

fn parse_type_parameter_with_phantom_decl(
    tokens: &mut Lexer,
) -> Result<DatatypeTypeParameter, ParseError<Loc, anyhow::Error>> {
    let is_phantom = if tokens.peek() == Tok::NameValue && tokens.content() == "phantom" {
        tokens.advance()?;
        true
    } else {
        false
    };
    let (type_var, abilities) = parse_type_parameter(tokens)?;
    Ok((is_phantom, type_var, abilities))
}

// TypeFormal: (TypeVar_, Kind) = {
//     <type_var: Sp<TypeVar>> <k: (":" <Ability> ("+" <Ability>)*)?> =>? {
// }

fn parse_type_parameter(
    tokens: &mut Lexer,
) -> Result<(TypeVar, BTreeSet<Ability>), ParseError<Loc, anyhow::Error>> {
    let type_var = parse_type_var(tokens)?;
    if tokens.peek() == Tok::Colon {
        tokens.advance()?; // consume the ":"
        let abilities = parse_list(
            tokens,
            |tokens| {
                if tokens.peek() == Tok::Plus {
                    tokens.advance()?;
                    Ok(true)
                } else {
                    Ok(false)
                }
            },
            parse_ability,
        )?;
        let mut ability_set = BTreeSet::new();
        for (ability, location) in abilities {
            let was_new_element = ability_set.insert(ability);
            if !was_new_element {
                return Err(ParseError::User {
                    location,
                    error: anyhow!("Duplicate ability '{}'", ability),
                });
            }
        }
        Ok((type_var, ability_set))
    } else {
        Ok((type_var, BTreeSet::new()))
    }
}

// TypeActuals: Vec<Type> = {
//     <tys: ('<' <Comma<Type>> ">")?> => { ... }
// }

fn parse_type_actuals(tokens: &mut Lexer) -> Result<Vec<Type>, ParseError<Loc, anyhow::Error>> {
    let tys = if tokens.peek() == Tok::Less {
        tokens.advance()?; // consume the '<'
        let list = parse_comma_list(tokens, &[Tok::Greater], parse_type, true)?;
        consume_token(tokens, Tok::Greater)?;
        list
    } else {
        vec![]
    };
    Ok(tys)
}

// NameAndTypeFormals: (String, Vec<(TypeVar_, Kind)>) = {
//     <n: NameBeginTy> <k: Comma<TypeFormal>> ">" => (n, k),
//     <n: Name> => (n, vec![]),
// }

fn parse_name_and_type_parameters<T, F>(
    tokens: &mut Lexer,
    param_parser: F,
) -> Result<(Symbol, Vec<T>), ParseError<Loc, anyhow::Error>>
where
    F: Fn(&mut Lexer) -> Result<T, ParseError<Loc, anyhow::Error>>,
{
    let mut has_types = false;
    let n = if tokens.peek() == Tok::NameBeginTyValue {
        has_types = true;
        parse_name_begin_ty(tokens)?
    } else {
        parse_name(tokens)?
    };
    let k = if has_types {
        let list = parse_comma_list(tokens, &[Tok::Greater], param_parser, true)?;
        consume_token(tokens, Tok::Greater)?;
        list
    } else {
        vec![]
    };
    Ok((n, k))
}

// NameAndTypeActuals: (String, Vec<Type>) = {
//     <n: NameBeginTy> '<' <tys: Comma<Type>> ">" => (n, tys),
//     <n: Name> => (n, vec![]),
// }

fn parse_name_and_type_actuals(
    tokens: &mut Lexer,
) -> Result<(Symbol, Vec<Type>), ParseError<Loc, anyhow::Error>> {
    let mut has_types = false;
    let n = if tokens.peek() == Tok::NameBeginTyValue {
        has_types = true;
        parse_name_begin_ty(tokens)?
    } else {
        parse_name(tokens)?
    };
    let tys = if has_types {
        let list = parse_comma_list(tokens, &[Tok::Greater], parse_type, true)?;
        consume_token(tokens, Tok::Greater)?;
        list
    } else {
        vec![]
    };
    Ok((n, tys))
}

// ArgDecl : (Var_, Type) = {
//     <v: Sp<Var>> ":" <t: Type> => (v, t)
// }

fn parse_arg_decl(tokens: &mut Lexer) -> Result<(Var, Type), ParseError<Loc, anyhow::Error>> {
    let v = parse_binding_var(tokens)?;
    consume_token(tokens, Tok::Colon)?;
    let t = parse_type(tokens)?;
    Ok((v, t))
}

// ReturnType: Vec<Type> = {
//     ":" <t: Type> <v: ("*" <Type>)*> => { ... }
// }

fn parse_return_type(tokens: &mut Lexer) -> Result<Vec<Type>, ParseError<Loc, anyhow::Error>> {
    consume_token(tokens, Tok::Colon)?;
    let t = parse_type(tokens)?;
    let mut v = vec![t];
    while tokens.peek() == Tok::Star {
        tokens.advance()?;
        v.push(parse_type(tokens)?);
    }
    Ok(v)
}

//**************************************************************************************************
// Modifiers
//**************************************************************************************************

/// Module-member modifiers (visibility, native, entry) parsed up front before
/// dispatching to the appropriate decl parser. Modeled on the source-language
/// `Modifiers` struct in `move-compiler/src/parser/syntax.rs`.
struct Modifiers {
    visibility: Option<(FunctionVisibility, Loc)>,
    native: Option<Loc>,
    entry: Option<Loc>,
}

impl Modifiers {
    fn empty() -> Self {
        Self {
            visibility: None,
            native: None,
            entry: None,
        }
    }
}

// ModuleMemberModifiers = <ModuleMemberModifier>*
// ModuleMemberModifier  = <Visibility> | "native" | "entry"
// Each modifier may appear at most once; any order is accepted.
fn parse_module_member_modifiers(
    tokens: &mut Lexer,
) -> Result<Modifiers, ParseError<Loc, anyhow::Error>> {
    let mut mods = Modifiers::empty();
    loop {
        match tokens.peek() {
            Tok::Public => {
                let vis_loc = current_token_loc(tokens);
                let vis = parse_visibility(tokens)?;
                if mods.visibility.is_some() {
                    return Err(duplicate_modifier_error(vis_loc, "visibility"));
                }
                mods.visibility = Some((vis, vis_loc));
            }
            Tok::Native => {
                let loc = current_token_loc(tokens);
                tokens.advance()?;
                if mods.native.is_some() {
                    return Err(duplicate_modifier_error(loc, "'native'"));
                }
                mods.native = Some(loc);
            }
            Tok::NameValue if tokens.content() == "entry" => {
                let loc = current_token_loc(tokens);
                tokens.advance()?;
                if mods.entry.is_some() {
                    return Err(duplicate_modifier_error(loc, "'entry'"));
                }
                mods.entry = Some(loc);
            }
            _ => break,
        }
    }
    Ok(mods)
}

fn duplicate_modifier_error(loc: Loc, modifier: &str) -> ParseError<Loc, anyhow::Error> {
    ParseError::InvalidToken {
        location: loc,
        message: format!("Duplicate {modifier} modifier"),
    }
}

fn check_no_modifier(
    modifier_loc: Option<Loc>,
    modifier_name: &str,
    decl: &str,
) -> Result<(), ParseError<Loc, anyhow::Error>> {
    if let Some(loc) = modifier_loc {
        return Err(ParseError::InvalidToken {
            location: loc,
            message: format!("'{modifier_name}' is not a valid modifier on {decl} declarations"),
        });
    }
    Ok(())
}

fn require_public_visibility(
    visibility: Option<(FunctionVisibility, Loc)>,
    decl_keyword_loc: Loc,
    decl: &str,
) -> Result<(), ParseError<Loc, anyhow::Error>> {
    match visibility {
        Some((FunctionVisibility::Public, _)) => Ok(()),
        Some((_, loc)) => Err(ParseError::InvalidToken {
            location: loc,
            message: format!("only 'public' visibility is supported on {decl} declarations"),
        }),
        None => Err(ParseError::InvalidToken {
            location: decl_keyword_loc,
            message: format!("{decl} declarations require an explicit 'public' visibility"),
        }),
    }
}

// Visibility : FunctionVisibility = {
//   (Public("(" "friend" ")")?)?
// }
fn parse_visibility(
    tokens: &mut Lexer,
) -> Result<FunctionVisibility, ParseError<Loc, anyhow::Error>> {
    let visibility = if match_token(tokens, Tok::Public)? {
        if match_token(tokens, Tok::LParen)? {
            let sub_token = tokens.peek();
            if sub_token != Tok::Friend {
                return Err(ParseError::InvalidToken {
                    location: current_token_loc(tokens),
                    message: format!("expected Tok::Friend, not {:?}", sub_token),
                });
            }
            tokens.advance()?;
            consume_token(tokens, Tok::RParen)?;
            FunctionVisibility::Friend
        } else {
            FunctionVisibility::Public
        }
    } else {
        FunctionVisibility::Internal
    };
    Ok(visibility)
}

// FunctionDecl : (FunctionName, Function_) = {
//   <f: Sp<MoveFunctionDecl>> => (f.value.0, Spanned { span: f.loc, value: f.value.1 }),
//   <f: Sp<NativeFunctionDecl>> => (f.value.0, Spanned { span: f.loc, value: f.value.1 }),
// }

// MoveFunctionDecl : (FunctionName, Function) = {
//     <v: FunctionVisibility> <entry: "entry"?> "fun"
//     <name_and_type_parameters: NameAndTypeFormals>
//     "(" <args: (ArgDecl)*> ")" <ret: ReturnType?>
//         <acquires: AcquireList?>
//         <locals_body: FunctionBlock> =>? { ... }
// }

// NativeFunctionDecl: (FunctionName, Function) = {
//     <nat: NativeTag> <v: FunctionVisibility> <entry: "entry"?> "fun"
//     <name_and_type_parameters: NameAndTypeFormals>
//     "(" <args: Comma<ArgDecl>> ")" <ret: ReturnType?>
//         <acquires: AcquireList?>
//         ";" =>? { ... }
// }

fn parse_function_decl(
    tokens: &mut Lexer,
    start_loc: usize,
    modifiers: Modifiers,
) -> Result<(FunctionName, Function), ParseError<Loc, anyhow::Error>> {
    let Modifiers {
        visibility,
        native,
        entry,
    } = modifiers;
    let visibility = visibility
        .map(|(v, _)| v)
        .unwrap_or(FunctionVisibility::Internal);
    let is_native = native.is_some();
    let is_entry = entry.is_some();

    // The dispatcher in `parse_module` has already verified the upcoming
    // token is the `fun` keyword.
    debug_assert!(tokens.peek() == Tok::NameValue && tokens.content() == "fun");
    tokens.advance()?;

    let (name, type_parameters) = parse_name_and_type_parameters(tokens, parse_type_parameter)?;
    consume_token(tokens, Tok::LParen)?;
    let args = parse_comma_list(tokens, &[Tok::RParen], parse_arg_decl, true)?;
    consume_token(tokens, Tok::RParen)?;

    let ret = if tokens.peek() == Tok::Colon {
        Some(parse_return_type(tokens)?)
    } else {
        None
    };

    let body = if is_native {
        consume_token(tokens, Tok::Semicolon)?;
        FunctionBody::Native
    } else {
        let (locals, body) = parse_function_block_(tokens)?;
        FunctionBody::Move { locals, code: body }
    };

    let end_loc = tokens.previous_end_loc();
    let func_name = FunctionName(name);
    let func = Function_::new(
        make_loc(tokens.file_hash(), start_loc, end_loc),
        visibility,
        is_entry,
        args,
        ret.unwrap_or_default(),
        type_parameters,
        body,
    );

    Ok((
        func_name,
        spanned(tokens.file_hash(), start_loc, end_loc, func),
    ))
}

// FieldDecl : (Field_, Type) = {
//     <f: Sp<Field>> ":" <t: Type> => (f, t)
// }

fn parse_field_decl(tokens: &mut Lexer) -> Result<(Field, Type), ParseError<Loc, anyhow::Error>> {
    let f = parse_field(tokens)?;
    consume_token(tokens, Tok::Colon)?;
    let t = parse_type(tokens)?;
    Ok((f, t))
}

// StructDecl: StructDefinition_ = {
//     "public" "native"? "struct" <name_and_type_parameters: NameAndTypeFormals>
//         ("has" <Ability> ("," <Ability>)*)?
//         ( "{" <data: Comma<FieldDecl>> "}" | ";" )
// }
fn parse_struct_decl(
    tokens: &mut Lexer,
    start_loc: usize,
    modifiers: Modifiers,
) -> Result<StructDefinition, ParseError<Loc, anyhow::Error>> {
    let Modifiers {
        visibility,
        native,
        entry,
    } = modifiers;
    let struct_keyword_loc = current_token_loc(tokens);
    require_public_visibility(visibility, struct_keyword_loc, "struct")?;
    check_no_modifier(entry, "entry", "struct")?;
    let is_native = native.is_some();

    consume_token(tokens, Tok::Struct)?;
    let (name, type_parameters) =
        parse_name_and_type_parameters(tokens, parse_type_parameter_with_phantom_decl)?;

    let mut abilities = BTreeSet::new();
    if tokens.peek() == Tok::NameValue && tokens.content() == "has" {
        tokens.advance()?;
        let abilities_vec =
            parse_comma_list(tokens, &[Tok::LBrace, Tok::Semicolon], parse_ability, false)?;
        for (ability, location) in abilities_vec {
            let was_new_element = abilities.insert(ability);
            if !was_new_element {
                return Err(ParseError::User {
                    location,
                    error: anyhow!("Duplicate ability '{}'", ability),
                });
            }
        }
    }

    if is_native {
        consume_token(tokens, Tok::Semicolon)?;
        let end_loc = tokens.previous_end_loc();
        return Ok(spanned(
            tokens.file_hash(),
            start_loc,
            end_loc,
            StructDefinition_::native(abilities, name, type_parameters),
        ));
    }

    consume_token(tokens, Tok::LBrace)?;
    let fields = parse_comma_list(tokens, &[Tok::RBrace], parse_field_decl, true)?;
    consume_token(tokens, Tok::RBrace)?;
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(
        tokens.file_hash(),
        start_loc,
        end_loc,
        StructDefinition_::move_declared(abilities, name, type_parameters, fields),
    ))
}

// EnumDecl: EnumDefinition = {
//     "public" "enum" <name_and_type_parameters: NameAndTypeFormals>
//         ("has" <Ability> ("," <Ability>)*)?
//         "{" <data: Comma<VariantDecl>> "}"
// }
fn parse_enum_decl(
    tokens: &mut Lexer,
    start_loc: usize,
    modifiers: Modifiers,
) -> Result<EnumDefinition, ParseError<Loc, anyhow::Error>> {
    let Modifiers {
        visibility,
        native,
        entry,
    } = modifiers;
    let enum_keyword_loc = current_token_loc(tokens);
    require_public_visibility(visibility, enum_keyword_loc, "enum")?;
    check_no_modifier(native, "native", "enum")?;
    check_no_modifier(entry, "entry", "enum")?;

    consume_token(tokens, Tok::Enum)?;

    let (name, type_parameters) =
        parse_name_and_type_parameters(tokens, parse_type_parameter_with_phantom_decl)?;

    let mut abilities = BTreeSet::new();
    if tokens.peek() == Tok::NameValue && tokens.content() == "has" {
        tokens.advance()?;
        let abilities_vec =
            parse_comma_list(tokens, &[Tok::LBrace, Tok::Semicolon], parse_ability, false)?;
        for (ability, location) in abilities_vec {
            let was_new_element = abilities.insert(ability);
            if !was_new_element {
                return Err(ParseError::User {
                    location,
                    error: anyhow!("Duplicate ability '{}'", ability),
                });
            }
        }
    }

    consume_token(tokens, Tok::LBrace)?;
    let variants = parse_comma_list(tokens, &[Tok::RBrace], parse_variant_decl, true)?;
    consume_token(tokens, Tok::RBrace)?;
    let end_loc = tokens.previous_end_loc();
    Ok(spanned(
        tokens.file_hash(),
        start_loc,
        end_loc,
        EnumDefinition_::new(abilities, name, type_parameters, variants),
    ))
}

// VariantDecl: VariantDecl = {
//     <name_and_type_parameters:
//     NameAndTypeFormals> "{" <data: Comma<FieldDecl>> "}"
//     => { ... }
// }
fn parse_variant_decl(
    tokens: &mut Lexer,
) -> Result<VariantDefinition, ParseError<Loc, anyhow::Error>> {
    let start_loc = tokens.start_loc();

    let name = parse_name(tokens)?;

    consume_token(tokens, Tok::LBrace)?;
    let fields = parse_comma_list(tokens, &[Tok::RBrace], parse_field_decl, true)?;
    consume_token(tokens, Tok::RBrace)?;

    let end_loc = tokens.previous_end_loc();
    Ok(spanned(
        tokens.file_hash(),
        start_loc,
        end_loc,
        VariantDefinition_::new(name, fields),
    ))
}

// ConstantDecl: Constant = {
//     "const" <name: Name> ":" <ty: Type> "=" <value: ConstantValue> ";"
// }
// Constants take no module-member modifiers. The declared type is not checked
// against the value here — that is the bytecode verifier's job.
fn parse_constant_decl(
    tokens: &mut Lexer,
    modifiers: Modifiers,
) -> Result<Constant, ParseError<Loc, anyhow::Error>> {
    let Modifiers {
        visibility,
        native,
        entry,
    } = modifiers;
    if let Some((vis, loc)) = visibility {
        let modifier = match vis {
            FunctionVisibility::Public => "public",
            FunctionVisibility::Friend => "public(friend)",
            FunctionVisibility::Internal => unreachable!("not a parseable visibility"),
        };
        check_no_modifier(Some(loc), modifier, "constant")?;
    };
    check_no_modifier(native, "native", "constant")?;
    check_no_modifier(entry, "entry", "constant")?;

    consume_token(tokens, Tok::Const)?;
    let name_loc = current_token_loc(tokens);
    let name = ConstantName(parse_name(tokens)?);
    if !is_constant_name(name.0.as_str()) {
        return Err(ParseError::InvalidToken {
            location: name_loc,
            message: "constant names must begin with an uppercase letter".to_string(),
        });
    }
    consume_token(tokens, Tok::Colon)?;
    let signature = parse_type(tokens)?;
    consume_token(tokens, Tok::Equal)?;
    let value = parse_constant_value(tokens)?;
    consume_token(tokens, Tok::Semicolon)?;
    Ok(Constant {
        name,
        signature,
        value,
        is_error_constant: false,
    })
}

// ConstantValue: MoveValue = {
//     <i: U8 | U16 | U32 | U64 | U128 | U256>  // integer literals require a suffix
//     "true" | "false"
//     <a: AccountAddress>
//     <b: ByteArray>                           // h"..", lowered to vector<u8>
//     "vector" "(" <elems: Comma<ConstantValue>> ")"
// }
// Each value is self-describing, so the parsed `MoveValue` is independent of the constant's
// declared type.
fn parse_constant_value(tokens: &mut Lexer) -> Result<MoveValue, ParseError<Loc, anyhow::Error>> {
    // `vector(elem, ...)` — element values are self-describing; there is no
    // element-type annotation.
    if tokens.peek() == Tok::NameValue && tokens.content() == "vector" {
        tokens.advance()?; // consume `vector`
        consume_token(tokens, Tok::LParen)?;
        let elems = parse_comma_list(tokens, &[Tok::RParen], parse_constant_value, true)?;
        consume_token(tokens, Tok::RParen)?;
        return Ok(MoveValue::Vector(elems));
    }
    // `@addr` — named or literal address, mirroring address expressions.
    if tokens.peek() == Tok::At {
        tokens.advance()?;
        return Ok(MoveValue::Address(parse_account_address(tokens)?));
    }
    // A bare integer (no suffix) lexes as `U64Value`; constant values must be
    // self-describing, so require an explicit suffix.
    if tokens.peek() == Tok::U64Value && !tokens.content().ends_with("u64") {
        return Err(ParseError::InvalidToken {
            location: current_token_loc(tokens),
            message: "integer constant value requires a type suffix (e.g. 7u64)".to_string(),
        });
    }
    // Reuse the expression literal parser for scalars and byte arrays so the
    // numeric parsing (and its overflow behavior) is shared with expressions.
    let val = parse_copyable_val(tokens)?;
    Ok(copyable_val_to_move_value(val.value))
}

fn copyable_val_to_move_value(val: CopyableVal_) -> MoveValue {
    match val {
        CopyableVal_::Address(a) => MoveValue::Address(a),
        CopyableVal_::U8(i) => MoveValue::U8(i),
        CopyableVal_::U16(i) => MoveValue::U16(i),
        CopyableVal_::U32(i) => MoveValue::U32(i),
        CopyableVal_::U64(i) => MoveValue::U64(i),
        CopyableVal_::U128(i) => MoveValue::U128(i),
        CopyableVal_::U256(i) => MoveValue::U256(i),
        CopyableVal_::I8(i) => MoveValue::I8(i),
        CopyableVal_::I16(i) => MoveValue::I16(i),
        CopyableVal_::I32(i) => MoveValue::I32(i),
        CopyableVal_::I64(i) => MoveValue::I64(i),
        CopyableVal_::I128(i) => MoveValue::I128(i),
        CopyableVal_::I256(i) => MoveValue::I256(i),
        CopyableVal_::Bool(b) => MoveValue::Bool(b),
        CopyableVal_::ByteArray(bytes) => {
            MoveValue::Vector(bytes.into_iter().map(MoveValue::U8).collect())
        }
    }
}

// ModuleIdent: ModuleIdent = {
//     <a: AccountAddress> "::" <m: ModuleName> => ModuleIdent::new(m, a),
// }

fn parse_module_ident(tokens: &mut Lexer) -> Result<ModuleIdent, ParseError<Loc, anyhow::Error>> {
    let a = parse_account_address(tokens)?;
    consume_token(tokens, Tok::ColonColon)?;
    let m = parse_module_name(tokens)?;
    Ok(ModuleIdent::new(m, a))
}

// FriendDecl: ModuleIdent = {
//     "friend" <ident: ModuleIdent> ";" => { ... }
// }

fn parse_friend_decl(tokens: &mut Lexer) -> Result<ModuleIdent, ParseError<Loc, anyhow::Error>> {
    consume_token(tokens, Tok::Friend)?;
    let ident = parse_module_ident(tokens)?;
    consume_token(tokens, Tok::Semicolon)?;
    Ok(ident)
}

// ImportAlias: ModuleName = {
//     "as" <alias: ModuleName> => { ... }
// }

fn parse_import_alias(tokens: &mut Lexer) -> Result<ModuleName, ParseError<Loc, anyhow::Error>> {
    consume_token(tokens, Tok::As)?;
    let alias = parse_module_name(tokens)?;
    if alias == ModuleName::module_self() {
        panic!(
            "Invalid use of reserved module alias '{}'",
            ModuleName::self_name()
        );
    }
    Ok(alias)
}

// ImportDecl: ImportDefinition = {
//     "import" <ident: ModuleIdent> <alias: ImportAlias?> ";" => { ... }
// }

fn parse_import_decl(
    tokens: &mut Lexer,
) -> Result<ImportDefinition, ParseError<Loc, anyhow::Error>> {
    consume_token(tokens, Tok::Import)?;
    let ident = parse_module_ident(tokens)?;
    let alias = if tokens.peek() == Tok::As {
        Some(parse_import_alias(tokens)?)
    } else {
        None
    };
    consume_token(tokens, Tok::Semicolon)?;
    Ok(ImportDefinition::new(ident, alias))
}

// pub Module : ModuleDefinition = {
//     ["unpublishable"]
//     // `mvir` here is the IR-side keyword for what Move source calls `module`.
//     "mvir" <n: Name> "{"
//         <friends: (FriendDecl)*>
//         <imports: (ImportDecl)*>
//         <structs: (StructDecl)*>
//         <enums: (EnumDecl)*>
//         <functions: (FunctionDecl)*>
//     "}" =>? ModuleDefinition::new(n, imports, structs, functions),
// }

fn parse_module(tokens: &mut Lexer) -> Result<ModuleDefinition, ParseError<Loc, anyhow::Error>> {
    let publishable =
        if matches!(tokens.peek(), Tok::NameValue) && tokens.content() == "unpublishable" {
            tokens.advance()?;
            false
        } else {
            true
        };
    let start_loc = tokens.start_loc();
    consume_token(tokens, Tok::Mvir)?;
    let identifier = parse_module_ident(tokens)?;
    consume_token(tokens, Tok::LBrace)?;

    let mut friends = vec![];
    while tokens.peek() == Tok::Friend {
        friends.push(parse_friend_decl(tokens)?);
    }

    let mut imports = vec![];
    while tokens.peek() == Tok::Import {
        imports.push(parse_import_decl(tokens)?);
    }

    let mut structs: Vec<StructDefinition> = vec![];
    let mut enums: Vec<EnumDefinition> = vec![];
    let mut constants: Vec<Constant> = vec![];
    let mut functions: Vec<(FunctionName, Function)> = vec![];
    while tokens.peek() != Tok::RBrace {
        let decl_start_loc = tokens.start_loc();
        let modifiers = parse_module_member_modifiers(tokens)?;

        match tokens.peek() {
            Tok::Struct => {
                structs.push(parse_struct_decl(tokens, decl_start_loc, modifiers)?);
            }
            Tok::Enum => {
                enums.push(parse_enum_decl(tokens, decl_start_loc, modifiers)?);
            }
            Tok::Const => {
                constants.push(parse_constant_decl(tokens, modifiers)?);
            }
            // `fun` is detected by content (matching the existing `entry`
            // pattern); only function decls start with that keyword.
            Tok::NameValue if tokens.content() == "fun" => {
                functions.push(parse_function_decl(tokens, decl_start_loc, modifiers)?);
            }
            _ => {
                return Err(ParseError::InvalidToken {
                    location: current_token_loc(tokens),
                    message: "expected 'const', 'struct', 'enum', or 'fun' declaration".to_string(),
                });
            }
        }
    }
    tokens.advance()?; // consume the RBrace
    let end_loc = tokens.previous_end_loc();
    let loc = make_loc(tokens.file_hash(), start_loc, end_loc);

    Ok(ModuleDefinition::new(
        None,
        loc,
        publishable,
        identifier,
        friends,
        imports,
        vec![],
        structs,
        enums,
        constants,
        functions,
    ))
}

// pub ScriptOrModule: ScriptOrModule = {
//     <s: Script> => ScriptOrModule::Script(s),
//     <m: Module> => ScriptOrModule::Module(m),
// }

pub fn parse_module_string(
    input: &str,
) -> Result<ModuleDefinition, ParseError<Loc, anyhow::Error>> {
    parse_module_string_with_named_addresses(input, &BTreeMap::new())
}

pub fn parse_module_string_with_named_addresses(
    input: &str,
    named_addresses: &BTreeMap<String, AccountAddress>,
) -> Result<ModuleDefinition, ParseError<Loc, anyhow::Error>> {
    let file_hash = FileHash::new(input);
    let mut tokens = Lexer::new(file_hash, input, named_addresses);
    tokens.advance()?;
    let unit = parse_module(&mut tokens)?;
    consume_token(&mut tokens, Tok::EOF)?;
    Ok(unit)
}
