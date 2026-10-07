// Copyright (c) The Move Contributors
// SPDX-License-Identifier: Apache-2.0

use crate::{
    diagnostics::DiagnosticReporter,
    expansion::ast::{Fields, ModuleIdent, Mutability, Value},
    hlir::translate::NEW_NAME_DELIM,
    ice, ice_assert,
    naming::ast::{self as N, Type, Var},
    parser::ast::{BinOp_, ConstantName, Field, VariantName},
    shared::{CompilationEnv, Identifier, program_info::ProgramInfo, unique_map::UniqueMap},
    typing::ast::{self as T, MatchArm_, MatchPattern, UnannotatedPat_ as TP},
};
use move_ir_types::location::*;
use move_proc_macros::growing_stack;
use move_symbol_pool::Symbol;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

//**************************************************************************************************
// Pattern Matrix Definitions for Matching
//**************************************************************************************************

#[derive(Clone, Debug)]
pub struct FringeEntry {
    pub var: Var,
    pub ty: Type,
}

pub type Binders = Vec<(Mutability, Var)>;
pub type PatBindings = BTreeMap<Var, (Mutability, FringeEntry)>;
pub type Guard = Option<Box<T::Exp>>;

/// A vector length equivalence class used during pattern specialization.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum VectorLength {
    Exact(usize),
    LongerThan(usize),
}

/// A fixed vector position, where `Back(1)` is the last element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorPosition {
    Front(usize),
    Back(usize),
}

/// The element columns represented for one vector length class.
#[derive(Clone, Debug)]
pub struct VectorSpecialization {
    pub length: VectorLength,
    pub positions: Vec<VectorPosition>,
}

#[derive(Clone, Debug)]
pub struct Arm {
    pub orig_pattern: MatchPattern,
    pub rhs_binders: BTreeSet<Var>,
    pub index: usize,
}

#[derive(Clone, Debug)]
pub struct PatternArm {
    pub pats: VecDeque<T::MatchPattern>,
    pub guard: Guard,
    pub arm: Arm,
}

#[derive(Clone, Debug)]
pub struct PatternMatrix {
    pub tys: Vec<Type>,
    pub loc: Loc,
    pub patterns: Vec<PatternArm>,
}

#[derive(Clone, Debug)]
pub struct ArmResult {
    pub loc: Loc,
    pub bindings: PatBindings,
    pub guard: Option<Box<T::Exp>>,
    pub arm: Arm,
}

//**************************************************************************************************
// Match Context
//**************************************************************************************************

/// A shared match context trait for use with counterexample generation in Typing and match
/// compilation in HLIR lowering.
pub trait MatchContext<const AFTER_TYPING: bool>: Sized {
    fn env(&self) -> &CompilationEnv;
    fn reporter(&self) -> &DiagnosticReporter<'_>;
    fn new_match_var(&mut self, name: String, loc: Loc) -> N::Var;
    fn program_info(&self) -> &ProgramInfo<AFTER_TYPING>;

    //********************************************
    // Helpers for Compiling Pattern Matricies
    //********************************************

    fn make_imm_ref_match_binders(
        &mut self,
        decl_fields: UniqueMap<Field, usize>,
        pattern_loc: Loc,
        arg_types: Fields<N::Type>,
    ) -> Vec<(Field, N::Var, N::Type)> {
        fn make_imm_ref_ty(ty: N::Type) -> N::Type {
            match ty.value.inner() {
                N::TypeInner::Ref(false, _) => ty,
                N::TypeInner::Ref(true, inner) => {
                    sp(ty.loc, N::TypeInner::Ref(false, inner.clone()).into())
                }
                _ => {
                    let loc = ty.loc;
                    sp(loc, N::TypeInner::Ref(false, ty).into())
                }
            }
        }

        let fields = order_fields_by_decl(self, decl_fields, arg_types.clone());
        fields
            .into_iter()
            .map(|(_, field_name, field_type)| {
                (
                    field_name,
                    self.new_match_var(field_name.to_string(), pattern_loc),
                    make_imm_ref_ty(field_type),
                )
            })
            .collect::<Vec<_>>()
    }

    fn make_unpack_binders(
        &mut self,
        decl_fields: UniqueMap<Field, usize>,
        pattern_loc: Loc,
        arg_types: Fields<N::Type>,
    ) -> Vec<(Field, N::Var, N::Type)> {
        let fields = order_fields_by_decl(self, decl_fields, arg_types.clone());
        fields
            .into_iter()
            .map(|(_, field_name, field_type)| {
                (
                    field_name,
                    self.new_match_var(field_name.to_string(), pattern_loc),
                    field_type,
                )
            })
            .collect::<Vec<_>>()
    }
}

//**************************************************************************************************
// Impls
//**************************************************************************************************

impl FringeEntry {
    pub fn into_move_exp(self) -> T::Exp {
        let FringeEntry { var, ty } = self;
        let move_exp = T::UnannotatedExp_::Move {
            from_user: false,
            var,
        };
        T::exp(ty, sp(var.loc, move_exp))
    }
}

impl PatternArm {
    fn pattern_empty(&self) -> bool {
        self.pats.is_empty()
    }

    /// Returns true if every entry is a wildcard or binder.
    fn is_wild_arm(&self) -> bool {
        self.pats
            .iter()
            .all(|pat| matches!(pat.pat.value, TP::Wildcard | TP::Binder(_, _)))
    }

    fn head_is_bindable_only<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
    ) -> bool {
        fn bindable_only<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
            context: &MC,
            pat: &MatchPattern,
        ) -> bool {
            match &pat.pat.value {
                TP::Binder(_, _) | TP::Wildcard => true,
                TP::At(_, inner) => bindable_only(context, inner),
                TP::Vector(..)
                | TP::BorrowVector(..)
                | TP::Variant(..)
                | TP::BorrowVariant(..)
                | TP::Struct(..)
                | TP::BorrowStruct(..)
                | TP::Literal(_)
                | TP::ErrorPat => false,
                TP::Constant(_, _) => {
                    eliminated_pattern_ice(context, pat.pat.loc, "constant");
                    false
                }
                TP::Or(_, _) => {
                    eliminated_pattern_ice(context, pat.pat.loc, "or");
                    false
                }
            }
        }
        self.pats
            .front()
            .is_some_and(|pat| bindable_only(context, pat))
    }

    fn all_wild_arm<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &mut self,
        context: &MC,
        fringe: &VecDeque<FringeEntry>,
    ) -> Option<ArmResult> {
        if self.is_wild_arm() {
            let bindings = self.make_arm_bindings(context, fringe);
            let PatternArm {
                pats: _,
                guard,
                arm,
            } = self;
            let arm = ArmResult {
                loc: arm.orig_pattern.pat.loc,
                bindings,
                guard: guard.clone(),
                arm: arm.clone(),
            };
            Some(arm)
        } else {
            None
        }
    }

    fn make_arm_bindings<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &mut self,
        context: &MC,
        fringe: &VecDeque<FringeEntry>,
    ) -> PatBindings {
        let mut bindings = BTreeMap::new();
        // If the lengths don't match, we have an error from typing
        ice_assert!(
            context.reporter(),
            self.pats.len() == fringe.len() || context.env().has_errors(),
            self.arm.orig_pattern.pat.loc,
            "mismatched length should have caused an error in typing"
        );
        for (pmut, subject) in self.pats.iter_mut().zip(fringe.iter()) {
            if let TP::Binder(mut_, x) = pmut.pat.value {
                if bindings.insert(x, (mut_, subject.clone())).is_some() {
                    panic!("ICE should have failed in naming");
                };
                pmut.pat.value = TP::Wildcard;
            }
        }
        bindings
    }

    fn first_variant<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
    ) -> Option<(VariantName, (Loc, Fields<Type>))> {
        if self.pats.is_empty() {
            return None;
        }

        fn first_variant_recur<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
            context: &MC,
            pat: MatchPattern,
        ) -> Option<(VariantName, (Loc, Fields<Type>))> {
            let ploc = pat.pat.loc;
            match pat.pat.value {
                TP::Variant(_, _, name, _, fields) => {
                    let ty_fields: Fields<Type> = fields.clone().map(|_, (ndx, (ty, _))| (ndx, ty));
                    Some((name, (pat.pat.loc, ty_fields)))
                }
                TP::BorrowVariant(_, _, _, name, _, fields) => {
                    let ty_fields: Fields<Type> = fields.clone().map(|_, (ndx, (ty, _))| (ndx, ty));
                    Some((name, (pat.pat.loc, ty_fields)))
                }
                TP::At(_, inner) => first_variant_recur(context, *inner),
                TP::Vector(..) | TP::BorrowVector(..) | TP::Struct(..) | TP::BorrowStruct(..) => {
                    None
                }
                TP::Binder(_, _) | TP::Literal(_) | TP::Wildcard | TP::ErrorPat => None,
                TP::Constant(_, _) => {
                    eliminated_pattern_ice(context, ploc, "constant");
                    None
                }
                TP::Or(_, _) => {
                    eliminated_pattern_ice(context, ploc, "or");
                    None
                }
            }
        }

        first_variant_recur(context, self.pats.front().unwrap().clone())
    }

    fn first_struct<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
    ) -> Option<(Loc, Fields<Type>)> {
        if self.pats.is_empty() {
            return None;
        }

        fn first_struct_recur<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
            context: &MC,
            pat: MatchPattern,
        ) -> Option<(Loc, Fields<Type>)> {
            let ploc = pat.pat.loc;
            match pat.pat.value {
                TP::Struct(_, _, _, fields) => {
                    let ty_fields: Fields<Type> = fields.clone().map(|_, (ndx, (ty, _))| (ndx, ty));
                    Some((pat.pat.loc, ty_fields))
                }
                TP::BorrowStruct(_, _, _, _, fields) => {
                    let ty_fields: Fields<Type> = fields.clone().map(|_, (ndx, (ty, _))| (ndx, ty));
                    Some((pat.pat.loc, ty_fields))
                }
                TP::At(_, inner) => first_struct_recur(context, *inner),
                TP::Vector(..) | TP::BorrowVector(..) | TP::Variant(..) | TP::BorrowVariant(..) => {
                    None
                }
                TP::Binder(_, _) | TP::Literal(_) | TP::Wildcard | TP::ErrorPat => None,
                TP::Constant(_, _) => {
                    eliminated_pattern_ice(context, ploc, "constant");
                    None
                }
                TP::Or(_, _) => {
                    eliminated_pattern_ice(context, ploc, "or");
                    None
                }
            }
        }

        first_struct_recur(context, self.pats.front().unwrap().clone())
    }

    fn first_lit<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
    ) -> Option<Value> {
        if self.pats.is_empty() {
            return None;
        }

        fn first_lit_recur<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
            context: &MC,
            pat: MatchPattern,
        ) -> Option<Value> {
            let ploc = pat.pat.loc;
            match pat.pat.value {
                TP::Literal(v) => Some(v),
                TP::At(_, inner) => first_lit_recur(context, *inner),
                TP::Vector(..)
                | TP::BorrowVector(..)
                | TP::Variant(_, _, _, _, _)
                | TP::BorrowVariant(_, _, _, _, _, _)
                | TP::Struct(..)
                | TP::BorrowStruct(..)
                | TP::Binder(_, _)
                | TP::Wildcard
                | TP::ErrorPat => None,
                TP::Constant(_, _) => {
                    eliminated_pattern_ice(context, ploc, "constant");
                    None
                }
                TP::Or(_, _) => {
                    eliminated_pattern_ice(context, ploc, "or");
                    None
                }
            }
        }

        first_lit_recur(context, self.pats.front().unwrap().clone())
    }

    fn first_vector<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
    ) -> Option<(Loc, Type, Type)> {
        fn first_vector_recur<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
            context: &MC,
            pat: MatchPattern,
        ) -> Option<(Loc, Type, Type)> {
            let ploc = pat.pat.loc;
            match pat.pat.value {
                TP::Vector(elem_ty, _, _, _) | TP::BorrowVector(_, elem_ty, _, _, _) => {
                    Some((ploc, *elem_ty, pat.ty))
                }
                TP::At(_, inner) => first_vector_recur(context, *inner),
                TP::Variant(..)
                | TP::BorrowVariant(..)
                | TP::Struct(..)
                | TP::BorrowStruct(..)
                | TP::Binder(_, _)
                | TP::Literal(_)
                | TP::Wildcard
                | TP::ErrorPat => None,
                TP::Constant(_, _) => {
                    eliminated_pattern_ice(context, ploc, "constant");
                    None
                }
                TP::Or(_, _) => {
                    eliminated_pattern_ice(context, ploc, "or");
                    None
                }
            }
        }

        self.pats
            .front()
            .and_then(|pat| first_vector_recur(context, pat.clone()))
    }

    fn pop_front_or_ice<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
        pats: &mut VecDeque<T::MatchPattern>,
    ) -> Option<T::MatchPattern> {
        pats.pop_front().or_else(|| {
            if !context.env().has_errors() {
                context.reporter().add_diag(ice!((
                    self.arm.orig_pattern.pat.loc,
                    "ICE empty pattern in match specialization"
                )));
            }
            None
        })
    }

    fn specialize_vector<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
        specialization: &VectorSpecialization,
        arg_types: &[&Type],
    ) -> Option<(Binders, PatternArm)> {
        debug_assert_eq!(specialization.positions.len(), arg_types.len());
        let mut output = self.clone();
        let first_pattern = self.pop_front_or_ice(context, &mut output.pats)?;
        let loc = first_pattern.pat.loc;

        let push_wildcards = |output: &mut PatternArm| {
            for ty in arg_types
                .iter()
                .map(|ty| ty_to_wildcard_pattern((*ty).clone(), loc))
                .rev()
            {
                output.pats.push_front(ty);
            }
        };

        let specialize_parts = |output: &mut PatternArm,
                                prefix: Vec<MatchPattern>,
                                has_rest: bool,
                                suffix: Vec<MatchPattern>| {
            let fixed_len = prefix.len() + suffix.len();
            let applies = match specialization.length {
                VectorLength::Exact(length) => {
                    if has_rest {
                        length >= fixed_len
                    } else {
                        length == fixed_len
                    }
                }
                VectorLength::LongerThan(_) => has_rest,
            };
            if !applies {
                return false;
            }

            let pattern_at = |position: VectorPosition, ty: &Type| {
                match position {
                    VectorPosition::Front(index) => prefix.get(index).cloned().or_else(|| {
                        let VectorLength::Exact(length) = specialization.length else {
                            return None;
                        };
                        let suffix_start = length.checked_sub(suffix.len())?;
                        suffix.get(index.checked_sub(suffix_start)?).cloned()
                    }),
                    VectorPosition::Back(offset) => suffix
                        .len()
                        .checked_sub(offset)
                        .and_then(|index| suffix.get(index))
                        .cloned(),
                }
                .unwrap_or_else(|| ty_to_wildcard_pattern(ty.clone(), loc))
            };
            for pat in specialization
                .positions
                .iter()
                .zip(arg_types)
                .map(|(position, ty)| pattern_at(*position, ty))
                .rev()
            {
                output.pats.push_front(pat);
            }
            true
        };

        match first_pattern.pat.value {
            TP::Vector(_, prefix, rest, suffix) | TP::BorrowVector(_, _, prefix, rest, suffix) => {
                specialize_parts(&mut output, prefix, rest.is_some(), suffix)
                    .then_some((vec![], output))
            }
            TP::Binder(mut_, x) => {
                push_wildcards(&mut output);
                Some((vec![(mut_, x)], output))
            }
            TP::Wildcard => {
                push_wildcards(&mut output);
                Some((vec![], output))
            }
            TP::At(x, inner) => {
                output.pats.push_front(*inner);
                output
                    .specialize_vector(context, specialization, arg_types)
                    .map(|(mut binders, inner)| {
                        binders.push((Mutability::Imm, x));
                        (binders, inner)
                    })
            }
            TP::Variant(..)
            | TP::BorrowVariant(..)
            | TP::Struct(..)
            | TP::BorrowStruct(..)
            | TP::Literal(_)
            | TP::ErrorPat => None,
            TP::Constant(_, _) => {
                eliminated_pattern_ice(context, loc, "constant");
                None
            }
            TP::Or(_, _) => {
                eliminated_pattern_ice(context, loc, "or");
                None
            }
        }
    }

    fn specialize_variant<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
        ctor_name: &VariantName,
        arg_types: &Vec<&Type>,
    ) -> Option<(Binders, PatternArm)> {
        let mut output = self.clone();
        let first_pattern = self.pop_front_or_ice(context, &mut output.pats)?;
        let loc = first_pattern.pat.loc;
        match first_pattern.pat.value {
            TP::Variant(mident, enum_, name, _, fields)
            | TP::BorrowVariant(_, mident, enum_, name, _, fields)
                if &name == ctor_name =>
            {
                let field_pats = fields.clone().map(|_key, (ndx, (_, pat))| (ndx, pat));
                let Some(decl_fields) = context
                    .program_info()
                    .enum_variant_fields(&mident, &enum_, &name)
                else {
                    ice_assert!(
                        context.reporter(),
                        context.env().has_errors(),
                        loc,
                        "Missing enum variant fields in match specialization"
                    );
                    return None;
                };
                let ordered_pats = order_fields_by_decl(context, decl_fields, field_pats);
                for (_, _, pat) in ordered_pats.into_iter().rev() {
                    output.pats.push_front(pat);
                }
                Some((vec![], output))
            }
            TP::Variant(_, _, _, _, _) | TP::BorrowVariant(_, _, _, _, _, _) => None,
            TP::Vector(..)
            | TP::BorrowVector(..)
            | TP::Struct(_, _, _, _)
            | TP::BorrowStruct(_, _, _, _, _)
            | TP::Literal(_) => None,
            TP::Binder(mut_, x) => {
                for arg_type in arg_types
                    .clone()
                    .into_iter()
                    .map(|ty| ty_to_wildcard_pattern(ty.clone(), loc))
                    .rev()
                {
                    output.pats.push_front(arg_type);
                }
                Some((vec![(mut_, x)], output))
            }
            TP::Wildcard => {
                for arg_type in arg_types
                    .clone()
                    .into_iter()
                    .map(|ty| ty_to_wildcard_pattern(ty.clone(), loc))
                    .rev()
                {
                    output.pats.push_front(arg_type);
                }
                Some((vec![], output))
            }
            TP::At(x, inner) => {
                output.pats.push_front(*inner);
                output
                    .specialize_variant(context, ctor_name, arg_types)
                    .map(|(mut binders, inner)| {
                        binders.push((Mutability::Imm, x));
                        (binders, inner)
                    })
            }
            TP::ErrorPat => None,
            TP::Constant(_, _) => {
                eliminated_pattern_ice(context, loc, "constant");
                None
            }
            TP::Or(_, _) => {
                eliminated_pattern_ice(context, loc, "or");
                None
            }
        }
    }

    fn specialize_struct<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
        arg_types: &Vec<&Type>,
    ) -> Option<(Binders, PatternArm)> {
        let mut output = self.clone();
        let first_pattern = self.pop_front_or_ice(context, &mut output.pats)?;
        let loc = first_pattern.pat.loc;
        match first_pattern.pat.value {
            TP::Struct(mident, struct_, _, fields)
            | TP::BorrowStruct(_, mident, struct_, _, fields) => {
                let field_pats = fields.clone().map(|_key, (ndx, (_, pat))| (ndx, pat));
                let Some(decl_fields) = context.program_info().struct_fields(&mident, &struct_)
                else {
                    ice_assert!(
                        context.reporter(),
                        context.env().has_errors(),
                        loc,
                        "Native struct reached match specialization without a prior error"
                    );
                    return None;
                };
                let ordered_pats = order_fields_by_decl(context, decl_fields, field_pats);
                for (_, _, pat) in ordered_pats.into_iter().rev() {
                    output.pats.push_front(pat);
                }
                Some((vec![], output))
            }
            TP::Literal(_) => None,
            TP::Vector(..)
            | TP::BorrowVector(..)
            | TP::Variant(_, _, _, _, _)
            | TP::BorrowVariant(_, _, _, _, _, _) => None,
            TP::Binder(mut_, x) => {
                for arg_type in arg_types
                    .clone()
                    .into_iter()
                    .map(|ty| ty_to_wildcard_pattern(ty.clone(), loc))
                    .rev()
                {
                    output.pats.push_front(arg_type);
                }
                Some((vec![(mut_, x)], output))
            }
            TP::Wildcard => {
                for arg_type in arg_types
                    .clone()
                    .into_iter()
                    .map(|ty| ty_to_wildcard_pattern(ty.clone(), loc))
                    .rev()
                {
                    output.pats.push_front(arg_type);
                }
                Some((vec![], output))
            }
            TP::At(x, inner) => {
                output.pats.push_front(*inner);
                output
                    .specialize_struct(context, arg_types)
                    .map(|(mut binders, inner)| {
                        binders.push((Mutability::Imm, x));
                        (binders, inner)
                    })
            }
            TP::ErrorPat => None,
            TP::Constant(_, _) => {
                eliminated_pattern_ice(context, loc, "constant");
                None
            }
            TP::Or(_, _) => {
                eliminated_pattern_ice(context, loc, "or");
                None
            }
        }
    }

    fn specialize_literal<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
        literal: &Value,
    ) -> Option<(Binders, PatternArm)> {
        let mut output = self.clone();
        let first_pattern = self.pop_front_or_ice(context, &mut output.pats)?;
        let ploc = first_pattern.pat.loc;
        match first_pattern.pat.value {
            TP::Literal(v) if &v == literal => Some((vec![], output)),
            TP::Literal(_) => None,
            TP::Vector(..)
            | TP::BorrowVector(..)
            | TP::Variant(_, _, _, _, _)
            | TP::BorrowVariant(_, _, _, _, _, _)
            | TP::Struct(_, _, _, _)
            | TP::BorrowStruct(_, _, _, _, _) => None,
            TP::Binder(mut_, x) => Some((vec![(mut_, x)], output)),
            TP::Wildcard => Some((vec![], output)),
            TP::Constant(_, _) => {
                eliminated_pattern_ice(context, ploc, "constant");
                None
            }
            TP::Or(_, _) => {
                eliminated_pattern_ice(context, ploc, "or");
                None
            }
            TP::At(x, inner) => {
                output.pats.push_front(*inner);
                output
                    .specialize_literal(context, literal)
                    .map(|(mut binders, inner)| {
                        binders.push((Mutability::Imm, x));
                        (binders, inner)
                    })
            }
            TP::ErrorPat => None,
        }
    }

    fn specialize_default<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
    ) -> Option<(Binders, PatternArm)> {
        let mut output = self.clone();
        let first_pattern = self.pop_front_or_ice(context, &mut output.pats)?;
        let ploc = first_pattern.pat.loc;
        match first_pattern.pat.value {
            TP::Literal(_)
            | TP::Vector(..)
            | TP::BorrowVector(..)
            | TP::Variant(_, _, _, _, _)
            | TP::BorrowVariant(_, _, _, _, _, _)
            | TP::Struct(_, _, _, _)
            | TP::BorrowStruct(_, _, _, _, _) => None,
            TP::Binder(mut_, x) => Some((vec![(mut_, x)], output)),
            TP::Wildcard => Some((vec![], output)),
            TP::Constant(_, _) => {
                eliminated_pattern_ice(context, ploc, "constant");
                None
            }
            TP::Or(_, _) => {
                eliminated_pattern_ice(context, ploc, "or");
                None
            }
            TP::At(x, inner) => {
                output.pats.push_front(*inner);
                output
                    .specialize_default(context)
                    .map(|(mut binders, inner)| {
                        binders.push((Mutability::Imm, x));
                        (binders, inner)
                    })
            }
            TP::ErrorPat => None,
        }
    }
}

impl PatternMatrix {
    /// Converts a subject and match arms into a Pattern Matrix and the RHS arms (indexed by
    /// position in the vector). This process works as follows:
    /// - For each arm (pattern, guard, rhs):
    ///   - Add the RHS to the vector
    ///   - Split any OR patterns into their own pattern matrix entry, realizing each
    ///     independently. For each of these:
    ///     - Convert any CONSTANT patterns into a binding with a guard check for equality
    ///     - Store the original pattern on the entry, along with its RHS binders and arm index.
    ///     - Rewrite the pattern with the guard binders.
    ///     - Insert these resultant pattern into the pattern matrix, using the RHS index as the
    ///       index for all of them.
    pub fn from<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        context: &mut MC,
        loc: Loc,
        subject_ty: Type,
        arms: Vec<T::MatchArm>,
    ) -> (PatternMatrix, Vec<T::Exp>) {
        let tys = vec![subject_ty];
        let mut patterns = vec![];
        let mut rhss = vec![];
        for sp!(_, arm) in arms {
            let MatchArm_ {
                pattern,
                binders: _,
                guard,
                guard_binders,
                rhs_binders,
                rhs,
            } = arm;
            rhss.push(*rhs);
            let index = rhss.len() - 1;
            let new_patterns = flatten_or(pattern);
            for mut pat in new_patterns {
                let (guard, const_binders) = const_pats_to_guards(context, &mut pat, guard.clone());
                let arm = Arm {
                    orig_pattern: pat.clone(),
                    rhs_binders: rhs_binders.clone(),
                    index,
                };
                // Make a match pattern that only holds guard binders
                let guard_binders = guard_binders.union_with(&const_binders, |k, _, x| {
                    let msg = "Match compilation made a binder for this during const compilation";
                    context.reporter().add_diag(ice!((k.loc, msg)));
                    *x
                });
                let pat = apply_pattern_subst(context, pat, &guard_binders);
                patterns.push(PatternArm {
                    pats: VecDeque::from([pat]),
                    guard,
                    arm,
                });
            }
        }
        (PatternMatrix { tys, loc, patterns }, rhss)
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    pub fn patterns_empty(&self) -> bool {
        !self.patterns.is_empty() && self.patterns.iter().all(|pat| pat.pattern_empty())
    }

    pub fn all_errors(&self) -> bool {
        self.patterns.iter().all(|arm| {
            arm.pats
                .iter()
                .all(|pat| matches!(pat.pat.value, TP::ErrorPat))
        })
    }

    /// Returns true if each row's head pattern is a binder or wildcard
    /// (e.g., none discriminate the subject)
    pub fn first_column_all_binders<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
    ) -> bool {
        self.patterns
            .iter()
            .all(|pat| pat.head_is_bindable_only(context))
    }

    /// Returns true if there is an arm made up entirely of wildcards / binders with no guard.
    pub fn has_default_arm(&self) -> bool {
        self.patterns
            .iter()
            .any(|pat| pat.is_wild_arm() && pat.guard.is_none())
    }

    pub fn wild_tree_opt<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &mut self,
        context: &MC,
        fringe: &VecDeque<FringeEntry>,
    ) -> Option<Vec<ArmResult>> {
        // NB: If the first row is all wild, we need to collect _all_ wild rows that have guards
        // until we find one that does not. If we do not find one without a guard, then this isn't
        // a wild tree. If it is a wild tree, we can mutate the entire prefix of wild rows into
        // binders and return the bindings for the first unguarded one (GH-25790).
        let stop = self
            .patterns
            .iter()
            .take_while(|pat| pat.is_wild_arm())
            .position(|pat| pat.guard.is_none())?;
        Some(
            self.patterns[..=stop]
                .iter_mut()
                .map(|pat| pat.all_wild_arm(context, fringe).unwrap())
                .collect(),
        )
    }

    pub fn specialize_vector<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
        specialization: &VectorSpecialization,
        arg_types: Vec<&Type>,
    ) -> (Binders, PatternMatrix) {
        let mut patterns = vec![];
        let mut bindings = vec![];
        let loc = self.loc;
        for entry in &self.patterns {
            if let Some((mut new_bindings, arm)) =
                entry.specialize_vector(context, specialization, &arg_types)
            {
                bindings.append(&mut new_bindings);
                patterns.push(arm);
            }
        }
        let tys = arg_types
            .into_iter()
            .cloned()
            .chain(self.tys.clone().into_iter().skip(1))
            .collect();
        (bindings, PatternMatrix { tys, loc, patterns })
    }

    pub fn specialize_variant<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
        ctor_name: &VariantName,
        arg_types: Vec<&Type>,
    ) -> (Binders, PatternMatrix) {
        let mut patterns = vec![];
        let mut bindings = vec![];
        let loc = self.loc;
        for entry in &self.patterns {
            if let Some((mut new_bindings, arm)) =
                entry.specialize_variant(context, ctor_name, &arg_types)
            {
                bindings.append(&mut new_bindings);
                patterns.push(arm)
            }
        }
        let tys = arg_types
            .into_iter()
            .cloned()
            .chain(self.tys.clone().into_iter().skip(1))
            .collect::<Vec<_>>();
        let matrix = PatternMatrix { tys, loc, patterns };
        (bindings, matrix)
    }

    pub fn specialize_struct<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
        arg_types: Vec<&Type>,
    ) -> (Binders, PatternMatrix) {
        let mut patterns = vec![];
        let mut bindings = vec![];
        let loc = self.loc;
        for entry in &self.patterns {
            if let Some((mut new_bindings, arm)) = entry.specialize_struct(context, &arg_types) {
                bindings.append(&mut new_bindings);
                patterns.push(arm)
            }
        }
        let tys = arg_types
            .into_iter()
            .cloned()
            .chain(self.tys.clone().into_iter().skip(1))
            .collect::<Vec<_>>();
        let matrix = PatternMatrix { tys, loc, patterns };
        (bindings, matrix)
    }

    pub fn specialize_literal<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
        lit: &Value,
    ) -> (Binders, PatternMatrix) {
        let mut patterns = vec![];
        let mut bindings = vec![];
        let loc = self.loc;
        for entry in &self.patterns {
            if let Some((mut new_bindings, arm)) = entry.specialize_literal(context, lit) {
                bindings.append(&mut new_bindings);
                patterns.push(arm)
            }
        }
        let tys = self.tys[1..].to_vec();
        let matrix = PatternMatrix { tys, loc, patterns };
        (bindings, matrix)
    }

    pub fn specialize_default<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
    ) -> (Binders, PatternMatrix) {
        let mut patterns = vec![];
        let mut bindings = vec![];
        let loc = self.loc;
        for entry in &self.patterns {
            if let Some((mut new_bindings, arm)) = entry.specialize_default(context) {
                bindings.append(&mut new_bindings);
                patterns.push(arm)
            }
        }
        let tys = self.tys[1..].to_vec();
        let matrix = PatternMatrix { tys, loc, patterns };
        (bindings, matrix)
    }

    pub fn first_vector_types<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
    ) -> Option<(Loc, Type, Type)> {
        self.patterns
            .iter()
            .find_map(|pat| pat.first_vector(context))
    }

    pub fn vector_specializations(&self) -> Vec<VectorSpecialization> {
        fn fixed_sides(pat: &MatchPattern) -> Option<(usize, usize)> {
            match &pat.pat.value {
                TP::Vector(_, prefix, _, suffix) | TP::BorrowVector(_, _, prefix, _, suffix) => {
                    Some((prefix.len(), suffix.len()))
                }
                TP::At(_, inner) => fixed_sides(inner),
                _ => None,
            }
        }

        let (max_prefix, max_suffix) = self
            .patterns
            .iter()
            .filter_map(|arm| arm.pats.front().and_then(fixed_sides))
            .fold((0, 0), |(max_prefix, max_suffix), (prefix, suffix)| {
                (max_prefix.max(prefix), max_suffix.max(suffix))
            });
        let threshold = max_prefix + max_suffix;
        (0..=threshold)
            .map(|length| VectorSpecialization {
                length: VectorLength::Exact(length),
                positions: (0..length).map(VectorPosition::Front).collect(),
            })
            .chain(std::iter::once(VectorSpecialization {
                length: VectorLength::LongerThan(threshold),
                positions: (0..max_prefix)
                    .map(VectorPosition::Front)
                    .chain((1..=max_suffix).rev().map(VectorPosition::Back))
                    .collect(),
            }))
            .collect()
    }

    pub fn first_variant_ctors<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
    ) -> BTreeMap<VariantName, (Loc, Fields<Type>)> {
        self.patterns
            .iter()
            .flat_map(|pat| pat.first_variant(context))
            .collect()
    }

    pub fn first_struct_ctors<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
    ) -> Option<(Loc, Fields<Type>)> {
        self.patterns
            .iter()
            .find_map(|pat| pat.first_struct(context))
    }

    pub fn first_lits<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        &self,
        context: &MC,
    ) -> BTreeSet<Value> {
        self.patterns
            .iter()
            .flat_map(|pat| pat.first_lit(context))
            .collect()
    }

    pub fn has_guards(&self) -> bool {
        self.patterns.iter().any(|pat| pat.guard.is_some())
    }

    pub fn remove_guarded_arms(&mut self) {
        let pats = std::mem::take(&mut self.patterns);
        self.patterns = pats.into_iter().filter(|pat| pat.guard.is_none()).collect();
    }
}

//**************************************************************************************************
// Helper Functions
//**************************************************************************************************

fn ty_to_wildcard_pattern(ty: Type, loc: Loc) -> T::MatchPattern {
    T::MatchPattern {
        ty,
        pat: sp(loc, T::UnannotatedPat_::Wildcard),
    }
}

/// `TP::Constant` and `TP::Or` are removed by `const_pats_to_guards` and `flatten_or` before a
/// `PatternMatrix` is built, so one reaching match compilation means the matrix was built from raw
/// patterns.
fn eliminated_pattern_ice<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
    context: &MC,
    loc: Loc,
    form: &str,
) {
    context.reporter().add_diag(ice!((
        loc,
        format!("ICE {form} pattern in match compilation")
    )));
}

// NB: this converts any binders not in `env` to wildcards, and strips any `at` pattern binders
// that is not in the `env`
fn apply_pattern_subst<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
    context: &MC,
    pat: MatchPattern,
    env: &UniqueMap<Var, Var>,
) -> MatchPattern {
    fn rest_subst(rest: T::VectorRest, env: &UniqueMap<Var, Var>) -> T::VectorRest {
        match rest {
            T::VectorRest::Wildcard(loc) => T::VectorRest::Wildcard(loc),
            T::VectorRest::Binder(mut_, var) => env
                .get(&var)
                .map(|subst| T::VectorRest::Binder(mut_, sp(var.loc, subst.value)))
                .unwrap_or(T::VectorRest::Wildcard(var.loc)),
        }
    }

    let MatchPattern {
        ty,
        pat: sp!(ploc, pat),
    } = pat;
    let new_pat = match pat {
        TP::Vector(elem_ty, prefix, rest, suffix) => TP::Vector(
            elem_ty,
            prefix
                .into_iter()
                .map(|pat| apply_pattern_subst(context, pat, env))
                .collect(),
            rest.map(|rest| rest_subst(rest, env)),
            suffix
                .into_iter()
                .map(|pat| apply_pattern_subst(context, pat, env))
                .collect(),
        ),
        TP::BorrowVector(mut_, elem_ty, prefix, rest, suffix) => TP::BorrowVector(
            mut_,
            elem_ty,
            prefix
                .into_iter()
                .map(|pat| apply_pattern_subst(context, pat, env))
                .collect(),
            rest.map(|rest| rest_subst(rest, env)),
            suffix
                .into_iter()
                .map(|pat| apply_pattern_subst(context, pat, env))
                .collect(),
        ),
        TP::Variant(m, e, v, ta, spats) => {
            let out_fields =
                spats.map(|_, (ndx, (t, pat))| (ndx, (t, apply_pattern_subst(context, pat, env))));
            TP::Variant(m, e, v, ta, out_fields)
        }
        TP::BorrowVariant(mut_, m, e, v, ta, spats) => {
            let out_fields =
                spats.map(|_, (ndx, (t, pat))| (ndx, (t, apply_pattern_subst(context, pat, env))));
            TP::BorrowVariant(mut_, m, e, v, ta, out_fields)
        }
        TP::Struct(m, s, ta, spats) => {
            let out_fields =
                spats.map(|_, (ndx, (t, pat))| (ndx, (t, apply_pattern_subst(context, pat, env))));
            TP::Struct(m, s, ta, out_fields)
        }
        TP::BorrowStruct(mut_, m, s, ta, spats) => {
            let out_fields =
                spats.map(|_, (ndx, (t, pat))| (ndx, (t, apply_pattern_subst(context, pat, env))));
            TP::BorrowStruct(mut_, m, s, ta, out_fields)
        }
        TP::At(x, inner) => {
            let xloc = x.loc;
            // Since we are only applying the guard environment, this may be unused here.
            // If it is, we simply elide the `@` form.
            if let Some(y) = env.get(&x) {
                TP::At(
                    sp(xloc, y.value),
                    Box::new(apply_pattern_subst(context, *inner, env)),
                )
            } else {
                apply_pattern_subst(context, *inner, env).pat.value
            }
        }
        TP::Binder(mut_, x) => {
            let xloc = x.loc;
            if let Some(y) = env.get(&x) {
                TP::Binder(mut_, sp(xloc, y.value))
            } else {
                TP::Wildcard
            }
        }
        pat @ (TP::Literal(_) | TP::ErrorPat | TP::Wildcard) => pat,
        TP::Constant(_, _) => {
            eliminated_pattern_ice(context, ploc, "constant");
            TP::ErrorPat
        }
        TP::Or(_, _) => {
            eliminated_pattern_ice(context, ploc, "or");
            TP::ErrorPat
        }
    };
    MatchPattern {
        ty,
        pat: sp(ploc, new_pat),
    }
}

fn flatten_or(pat: MatchPattern) -> Vec<MatchPattern> {
    let ploc = pat.pat.loc;
    match pat.pat.value {
        TP::Vector(elem_ty, prefix, rest, suffix) => {
            let prefixes = combine_pattern_vec(prefix.into_iter().map(flatten_or).collect());
            let suffixes = combine_pattern_vec(suffix.into_iter().map(flatten_or).collect());
            prefixes
                .into_iter()
                .flat_map(|prefix| {
                    let elem_ty = elem_ty.clone();
                    let ty = pat.ty.clone();
                    let rest = rest.clone();
                    suffixes.iter().cloned().map(move |suffix| {
                        T::pat(
                            ty.clone(),
                            sp(
                                ploc,
                                TP::Vector(elem_ty.clone(), prefix.clone(), rest.clone(), suffix),
                            ),
                        )
                    })
                })
                .collect()
        }
        TP::BorrowVector(mut_, elem_ty, prefix, rest, suffix) => {
            let prefixes = combine_pattern_vec(prefix.into_iter().map(flatten_or).collect());
            let suffixes = combine_pattern_vec(suffix.into_iter().map(flatten_or).collect());
            prefixes
                .into_iter()
                .flat_map(|prefix| {
                    let elem_ty = elem_ty.clone();
                    let ty = pat.ty.clone();
                    let rest = rest.clone();
                    suffixes.iter().cloned().map(move |suffix| {
                        T::pat(
                            ty.clone(),
                            sp(
                                ploc,
                                TP::BorrowVector(
                                    mut_,
                                    elem_ty.clone(),
                                    prefix.clone(),
                                    rest.clone(),
                                    suffix,
                                ),
                            ),
                        )
                    })
                })
                .collect()
        }
        TP::Constant(_, _) | TP::Literal(_) | TP::Binder(_, _) | TP::Wildcard | TP::ErrorPat => {
            vec![pat]
        }
        TP::Variant(_, _, _, _, ref pats)
        | TP::BorrowVariant(_, _, _, _, _, ref pats)
        | TP::Struct(_, _, _, ref pats)
        | TP::BorrowStruct(_, _, _, _, ref pats)
            if pats.is_empty() =>
        {
            vec![pat]
        }
        TP::Variant(m, e, v, ta, spats) => {
            let all_spats = spats.map(|_, (ndx, (t, pat))| (ndx, (t, flatten_or(pat))));
            let fields_lists: Vec<Fields<(Type, MatchPattern)>> = combine_pattern_fields(all_spats);
            fields_lists
                .into_iter()
                .map(|field_list| MatchPattern {
                    ty: pat.ty.clone(),
                    pat: sp(ploc, TP::Variant(m, e, v, ta.clone(), field_list)),
                })
                .collect::<Vec<_>>()
        }
        TP::BorrowVariant(mut_, m, e, v, ta, spats) => {
            let all_spats = spats.map(|_, (ndx, (t, pat))| (ndx, (t, flatten_or(pat))));
            let fields_lists: Vec<Fields<(Type, MatchPattern)>> = combine_pattern_fields(all_spats);
            fields_lists
                .into_iter()
                .map(|field_list| MatchPattern {
                    ty: pat.ty.clone(),
                    pat: sp(
                        ploc,
                        TP::BorrowVariant(mut_, m, e, v, ta.clone(), field_list),
                    ),
                })
                .collect::<Vec<_>>()
        }
        TP::Struct(m, s, ta, spats) => {
            let all_spats = spats.map(|_, (ndx, (t, pat))| (ndx, (t, flatten_or(pat))));
            let fields_lists: Vec<Fields<(Type, MatchPattern)>> = combine_pattern_fields(all_spats);
            fields_lists
                .into_iter()
                .map(|field_list| MatchPattern {
                    ty: pat.ty.clone(),
                    pat: sp(ploc, TP::Struct(m, s, ta.clone(), field_list)),
                })
                .collect::<Vec<_>>()
        }
        TP::BorrowStruct(mut_, m, s, ta, spats) => {
            let all_spats = spats.map(|_, (ndx, (t, pat))| (ndx, (t, flatten_or(pat))));
            let fields_lists: Vec<Fields<(Type, MatchPattern)>> = combine_pattern_fields(all_spats);
            fields_lists
                .into_iter()
                .map(|field_list| MatchPattern {
                    ty: pat.ty.clone(),
                    pat: sp(ploc, TP::BorrowStruct(mut_, m, s, ta.clone(), field_list)),
                })
                .collect::<Vec<_>>()
        }
        TP::Or(lhs, rhs) => {
            let mut lhs_rec = flatten_or(*lhs);
            let mut rhs_rec = flatten_or(*rhs);
            lhs_rec.append(&mut rhs_rec);
            lhs_rec
        }
        TP::At(x, inner) => flatten_or(*inner)
            .into_iter()
            .map(|pat| MatchPattern {
                ty: pat.ty.clone(),
                pat: sp(ploc, TP::At(x, Box::new(pat))),
            })
            .collect::<Vec<_>>(),
    }
}

// A BRIEF OVERVIEW OF CONSTANT MATCH HANDLING
//
// To handle constants, we need to do two things: first, we need to replace all of the constants in
// the patterns with _something_, and then we need to push the constant checks into guards in the
// right-hand side. We take advantage of existing assumptions for match compilation to accomplish
// this, allowing us to reuse the existing match compilation machinery:
//
// 1. We traverse the pattern mutably, replacing all constants with new, fresh variables.
// 2. We generate a new 'guard' variable that acts as the "guard variable map" entry for that
//    binder, indicating that this guard variable should be bound during match decision tree
//    compilation for guard checking. This guard variable, as all, is typed as an immutable
//    reference of the value in question.
// 3. We generate a guard check `guard_var == &const`.
//
// Finally, we hand back:
//
// 1. a new guard expression made up of the new guards plus the old guard (if any), in that order;
// 2. and a guard binder map that maps the new pattern variable to their new guard versions.
//
// As an example:
//
//  match (Option::Some(5)) {
//    Option::Some(y @ CONST) if (y#guard == 0) => rhs0,
//    Option::Some(x) if (x#guard == 1) => rhs1,
//    _ => rhs2
//  }
//
// will be translated as:
//
//  match (Option::Some(5)) {
//    Option::Some(y @ _match_var) if (_match_var#guard == &CONST && y#guard == 0) => rhs0,
//    Option::Some(x) if (x#guard == 1) => rhs1,
//    _ => rhs2
//  }
//
// At this point, match compilation can proceed normally.
//
// NB: Since `_match_var` is not in the `rhs_binders` list, it will be erased in the final arm.

/// Assumes `flatten_or` has already been performed.
fn const_pats_to_guards<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
    context: &mut MC,
    pat: &mut MatchPattern,
    guard: Option<Box<T::Exp>>,
) -> (Option<Box<T::Exp>>, UniqueMap<Var, Var>) {
    #[growing_stack]
    fn convert_recur<const AFTER_TYPING: bool, MC: MatchContext<AFTER_TYPING>>(
        context: &mut MC,
        input: &mut MatchPattern,
        guard_exps: &mut Vec<T::Exp>,
        guard_map: &mut UniqueMap<Var, Var>,
    ) {
        match &mut input.pat.value {
            TP::Constant(m, const_) => {
                let loc = input.pat.loc;
                let pat_var = context.new_match_var("const".to_string(), loc);
                let guard_var = context.new_match_var("const_guard".to_string(), loc);
                guard_map.add(pat_var, guard_var).expect("This cannot fail");
                let guard_exp = make_const_test(input.ty.clone(), guard_var, loc, *m, *const_);
                let MatchPattern { ty, pat: _ } = input;
                guard_exps.push(guard_exp);
                *input = T::pat(ty.clone(), sp(loc, TP::Binder(Mutability::Imm, pat_var)));
            }
            TP::Vector(_, prefix, _, suffix) | TP::BorrowVector(_, _, prefix, _, suffix) => {
                for pat in prefix.iter_mut().chain(suffix) {
                    convert_recur(context, pat, guard_exps, guard_map);
                }
            }
            TP::Variant(_, _, _, _, fields)
            | TP::BorrowVariant(_, _, _, _, _, fields)
            | TP::Struct(_, _, _, fields)
            | TP::BorrowStruct(_, _, _, _, fields) => {
                for (_, _, (_, (_, rhs))) in fields.iter_mut() {
                    convert_recur(context, rhs, guard_exps, guard_map);
                }
            }
            TP::At(_, inner) => convert_recur(context, inner, guard_exps, guard_map),
            TP::Literal(_) | TP::Binder(_, _) | TP::Wildcard | TP::ErrorPat => (),
            TP::Or(_, _) => eliminated_pattern_ice(context, input.pat.loc, "or"),
        }
    }

    fn combine_guards(mut guards: Vec<T::Exp>, guard: Option<Box<T::Exp>>) -> Option<Box<T::Exp>> {
        if let Some(guard) = guard {
            guards.push(*guard);
        }
        let Some(mut guard) = guards.pop() else {
            return None;
        };
        while let Some(new_guard) = guards.pop() {
            // FIXME: No good `Loc` to use here...
            guard = make_and_test(new_guard.exp.loc, new_guard, guard);
        }
        Some(Box::new(guard))
    }

    let mut const_guards = vec![];
    let mut const_guard_map = UniqueMap::new();

    convert_recur(context, pat, &mut const_guards, &mut const_guard_map);
    (combine_guards(const_guards, guard), const_guard_map)
}

fn combine_pattern_vec(mut patterns: Vec<Vec<MatchPattern>>) -> Vec<Vec<MatchPattern>> {
    let Some(head) = patterns.pop() else {
        return vec![vec![]];
    };
    combine_pattern_vec(patterns)
        .into_iter()
        .flat_map(|prefix| {
            head.iter().cloned().map(move |pat| {
                let mut result = prefix.clone();
                result.push(pat);
                result
            })
        })
        .collect()
}

fn combine_pattern_fields(
    fields: Fields<(Type, Vec<MatchPattern>)>,
) -> Vec<Fields<(Type, MatchPattern)>> {
    type VFields = Vec<(Field, (usize, (Type, MatchPattern)))>;
    type VVFields = Vec<(Field, (usize, (Type, Vec<MatchPattern>)))>;

    fn combine_recur(vec: &mut VVFields) -> Vec<VFields> {
        if let Some((f, (ndx, (ty, pats)))) = vec.pop() {
            let rec_fields = combine_recur(vec);
            let mut output = vec![];
            for entry in rec_fields {
                for pat in pats.clone() {
                    let mut entry = entry.clone();
                    entry.push((f, (ndx, (ty.clone(), pat))));
                    output.push(entry);
                }
            }
            output
        } else {
            // Base case: a single match of no fields. We must have at least one, or else we would
            // not have called `combine_match_patterns`.
            vec![vec![]]
        }
    }

    let mut vvfields: VVFields = fields.into_iter().collect::<Vec<_>>();
    let output_vec = combine_recur(&mut vvfields);
    output_vec
        .into_iter()
        .map(|vfields| UniqueMap::maybe_from_iter(vfields.into_iter()).unwrap())
        .collect::<Vec<_>>()
}

/// Helper function for creating an ordered list of fields Field information and Fields.
pub fn order_fields_by_decl<
    const AFTER_TYPING: bool,
    MC: MatchContext<AFTER_TYPING>,
    T: std::fmt::Debug,
>(
    context: &MC,
    decl_fields: UniqueMap<Field, usize>,
    fields: Fields<T>,
) -> Vec<(usize, Field, T)> {
    let field_len = decl_fields.len();
    let mut texp_fields: Vec<(usize, Field, T)> = fields
        .into_iter()
        .map(|(f, (exp_idx, t))| {
            // If the field is not a valid one, typing will produce an error.
            // So keep the field in a consistent order, but after all of the
            // valid fields.
            let decl_idx_opt = decl_fields.get(&f).copied();
            ice_assert!(
                context.reporter(),
                decl_idx_opt.is_some() || context.env().has_errors(),
                f.loc(),
                "field '{}' is unbound but there are no errors",
                f,
            );
            let decl_idx = decl_idx_opt.unwrap_or(field_len + exp_idx);
            (decl_idx, f, t)
        })
        .collect();
    texp_fields.sort_by_key(|(decl_idx, _, _)| *decl_idx);
    texp_fields
}

pub const MATCH_TEMP_PREFIX: &str = "__match_tmp%";

// Expression Creation Helpers
// NOTE: this _must_ be a string that a user cannot write, as otherwise we could incorrectly shadow
// macro-expanded names.
/// Create a new name for match variable usage.
pub fn new_match_var_name(name: &str, id: usize) -> Symbol {
    format!("{MATCH_TEMP_PREFIX}{NEW_NAME_DELIM}{name}{NEW_NAME_DELIM}{id}").into()
}

// Since these are guards, we need to borrow the constant
fn make_const_test(ty: N::Type, var: N::Var, loc: Loc, m: ModuleIdent, c: ConstantName) -> T::Exp {
    use T::UnannotatedExp_ as E;
    let base_ty = sp(loc, ty.value.base_type_());
    let ref_ty = sp(loc, N::TypeInner::Ref(false, base_ty.clone()).into());
    let var_exp = T::exp(
        ref_ty.clone(),
        sp(
            loc,
            E::Move {
                from_user: false,
                var,
            },
        ),
    );
    let const_exp = {
        // We're in a guard, so we need to borrow the constant immutable.
        let const_exp = T::exp(base_ty, sp(loc, E::Constant(m, c)));
        let borrow_exp = E::TempBorrow(false, Box::new(const_exp));
        Box::new(T::exp(ref_ty, sp(loc, borrow_exp)))
    };
    make_eq_test(loc, var_exp, *const_exp)
}

pub fn make_eq_test(loc: Loc, lhs: T::Exp, rhs: T::Exp) -> T::Exp {
    let bool = N::Type_::bool(loc);
    let equality_exp_ = T::UnannotatedExp_::BinopExp(
        Box::new(lhs),
        sp(loc, BinOp_::Eq),
        Box::new(bool.clone()),
        Box::new(rhs),
    );
    T::exp(bool, sp(loc, equality_exp_))
}

fn make_and_test(loc: Loc, lhs: T::Exp, rhs: T::Exp) -> T::Exp {
    let bool = N::Type_::bool(loc);
    let equality_exp_ = T::UnannotatedExp_::BinopExp(
        Box::new(lhs),
        sp(loc, BinOp_::And),
        Box::new(bool.clone()),
        Box::new(rhs),
    );
    T::exp(bool, sp(loc, equality_exp_))
}
