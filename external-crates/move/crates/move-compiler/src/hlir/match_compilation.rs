// Copyright (c) The Move Contributors
// SPDX-License-Identifier: Apache-2.0

use crate::{
    expansion::ast::{Fields, ModuleIdent, Mutability, Value, Value_},
    hlir::translate::Context,
    ice, ice_assert,
    naming::ast::{self as N, BuiltinTypeName_, Type, Type_, UseFuns, Var},
    parser::ast::{BinOp_, DatatypeName, Field, FunctionName, VariantName},
    shared::{
        ast_debug::{AstDebug, AstWriter},
        matching::*,
        program_info::DatatypeKind,
        string_utils::debug_print,
        unique_map::UniqueMap,
    },
    typing::ast::{self as T, MatchPattern, UnannotatedPat_ as TP},
};
use move_ir_types::location::*;
use move_proc_macros::growing_stack;
use move_symbol_pool::Symbol;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

//**************************************************************************************************
// Match Compilation
//**************************************************************************************************
// This mostly follows the classical Maranget (2008) implementation toward optimal decision trees.

#[derive(Debug, Clone)]
enum StructUnpack<T> {
    Default(T),
    Unpack(Vec<(Field, Var, Type)>, T),
}

#[derive(Debug, Clone)]
enum MatchTree {
    Leaf(Vec<ArmResult>),
    Failure,
    Node(MatchBindings, MatchNode),
}

#[derive(Debug, Clone)]
struct MatchBindings {
    subject: FringeEntry,     // subject for this match node
    subject_binders: Binders, // binders for the subject, if any
}

#[derive(Debug, Clone)]
struct VectorArm {
    length: VectorLength,
    elements: Vec<(VectorPosition, Var, Type)>,
    tree: Box<MatchTree>,
}

#[derive(Debug, Clone)]
enum MatchNode {
    Continue(Box<MatchTree>), // all binders / wildcards
    Switch(MatchSwitch),      // a switch on a subject with structure (literal, struct, or enum)
}

#[derive(Debug, Clone)]
enum MatchSwitch {
    Literal {
        arms: BTreeMap<Value, Box<MatchTree>>,
        default: Box<MatchTree>,
    },
    Vector {
        elem_ty: Type,
        arms: Vec<VectorArm>,
    },
    Struct {
        tyargs: Vec<Type>,
        unpack: StructUnpack<Box<MatchTree>>,
    },
    Enum {
        tyargs: Vec<Type>,
        arms: BTreeMap<VariantName, (Vec<(Field, Var, Type)>, Box<MatchTree>)>,
        default: Box<MatchTree>,
    },
}

impl MatchTree {
    fn continue_node(subject: FringeEntry, subject_binders: Binders, next: MatchTree) -> MatchTree {
        MatchTree::Node(
            MatchBindings {
                subject,
                subject_binders,
            },
            MatchNode::Continue(Box::new(next)),
        )
    }

    fn literal_switch(
        subject: FringeEntry,
        subject_binders: Binders,
        arms: BTreeMap<Value, Box<MatchTree>>,
        default: MatchTree,
    ) -> MatchTree {
        MatchTree::Node(
            MatchBindings {
                subject,
                subject_binders,
            },
            MatchNode::Switch(MatchSwitch::Literal {
                arms,
                default: Box::new(default),
            }),
        )
    }

    fn vector_switch(
        subject: FringeEntry,
        subject_binders: Binders,
        elem_ty: Type,
        arms: Vec<VectorArm>,
    ) -> MatchTree {
        MatchTree::Node(
            MatchBindings {
                subject,
                subject_binders,
            },
            MatchNode::Switch(MatchSwitch::Vector { elem_ty, arms }),
        )
    }

    fn struct_switch(
        subject: FringeEntry,
        subject_binders: Binders,
        tyargs: Vec<Type>,
        unpack: StructUnpack<Box<MatchTree>>,
    ) -> MatchTree {
        MatchTree::Node(
            MatchBindings {
                subject,
                subject_binders,
            },
            MatchNode::Switch(MatchSwitch::Struct { tyargs, unpack }),
        )
    }

    fn enum_switch(
        subject: FringeEntry,
        subject_binders: Binders,
        tyargs: Vec<Type>,
        arms: BTreeMap<VariantName, (Vec<(Field, Var, Type)>, Box<MatchTree>)>,
        default: MatchTree,
    ) -> MatchTree {
        MatchTree::Node(
            MatchBindings {
                subject,
                subject_binders,
            },
            MatchNode::Switch(MatchSwitch::Enum {
                tyargs,
                arms,
                default: Box::new(default),
            }),
        )
    }
}

pub(super) fn compile_match(
    context: &mut Context,
    result_type: &Type,
    subject: T::Exp,
    arms: Spanned<Vec<T::MatchArm>>,
) -> T::Exp {
    let loc = arms.loc;
    // if the subject type contains an error, we shouldn't have made it here, but in case we did,
    // just make the whole match an error instead of ICEing.
    if subject.ty.value.contains_error() {
        ice_assert!(
            context.reporter,
            context.env.has_errors(),
            loc,
            "Divergent or error match subject reached match compilation without a prior error"
        );
        let exp_value = sp(loc, T::UnannotatedExp_::UnresolvedError);
        return T::exp(result_type.clone(), exp_value);
    }
    // NB: `from` also flattens `or` and converts constants into guards.
    let (pattern_matrix, arms) = PatternMatrix::from(context, loc, subject.ty.clone(), arms.value);

    let (mut initial_binders, init_subject, match_subject) =
        make_initial_fringe(context, subject, loc);

    let match_tree = build_match_tree(context, VecDeque::from([match_subject]), pattern_matrix);
    debug_print!(
        context.debug.match_translation,
        ("match tree" => match_tree; sdbg),
        ("result type" => result_type)
    );
    let mut resolution_context = ResolutionContext {
        hlir_context: context,
        output_type: result_type,
        arms: &arms,
        arms_loc: loc,
    };
    let match_exp = match_tree_to_exp(&mut resolution_context, &init_subject, match_tree);

    let eloc = match_exp.exp.loc;
    let mut seq = VecDeque::new();
    seq.append(&mut initial_binders);
    seq.push_back(sp(eloc, T::SequenceItem_::Seq(Box::new(match_exp))));
    let exp_value = sp(eloc, T::UnannotatedExp_::Block((UseFuns::new(0), seq)));
    T::exp(result_type.clone(), exp_value)
}

/// Makes the initial fringe, including the bindings, subject, and imm-ref version of the subject
/// for use in the actual decision tree.
fn make_initial_fringe(
    context: &mut Context,
    subject: T::Exp,
    loc: Loc,
) -> (VecDeque<T::SequenceItem>, FringeEntry, FringeEntry) {
    let subject_var = context.new_match_var("unpack_subject".to_string(), loc);
    let subject_loc = subject.exp.loc;
    let match_var = context.new_match_var("match_subject".to_string(), loc);

    let subject_entry = FringeEntry {
        var: subject_var,
        ty: subject.ty.clone(),
    };
    let subject_borrow_rhs = make_var_ref(subject_entry.clone());

    let match_entry = FringeEntry {
        var: match_var,
        ty: subject_borrow_rhs.ty.clone(),
    };

    let subject_binder = {
        let lhs_loc = subject_loc;
        let lhs_lvalue = make_lvalue(
            subject_var,
            Mutability::Mut(subject_var.loc),
            subject.ty.clone(),
        );
        let binder = T::SequenceItem_::Bind(
            sp(lhs_loc, vec![lhs_lvalue]),
            vec![Some(subject.ty.clone())],
            Box::new(subject),
        );
        sp(lhs_loc, binder)
    };

    let subject_borrow = {
        let lhs_loc = loc;
        let lhs_lvalue = make_lvalue(match_var, Mutability::Imm, subject_borrow_rhs.ty.clone());
        let binder = T::SequenceItem_::Bind(
            sp(lhs_loc, vec![lhs_lvalue]),
            vec![Some(subject_borrow_rhs.ty.clone())],
            subject_borrow_rhs,
        );
        sp(lhs_loc, binder)
    };

    (
        VecDeque::from([subject_binder, subject_borrow]),
        subject_entry,
        match_entry,
    )
}

#[growing_stack]
fn build_match_tree(
    context: &mut Context,
    mut fringe: VecDeque<FringeEntry>,
    mut matrix: PatternMatrix,
) -> MatchTree {
    debug_print!(
        context.debug.match_specialization,
        ("-----\ncompiling with fringe queue entry" => fringe; sdbg)
    );

    if matrix.is_empty() {
        debug_print!(context.debug.match_specialization, (msg "empty matrix"));
        return MatchTree::Failure;
    }

    if let Some(leaf) = matrix.wild_tree_opt(context, &fringe) {
        debug_print!(context.debug.match_specialization, (msg "wild leaf"), ("matrix" => matrix));
        return MatchTree::Leaf(leaf);
    }

    let Some(subject) = fringe.pop_front() else {
        debug_print!(context.debug.match_specialization, (msg "empty fringe"));
        return MatchTree::Failure;
    };

    // If this is all just binders or wildcards, we just bind them and keep going; no need to
    // determine the type for discrimination.
    if matrix.first_column_all_binders(context) {
        let (subject_binders, default) = matrix.specialize_default(context);
        let next = build_match_tree(context, fringe, default);
        MatchTree::continue_node(subject, subject_binders, next)
    } else if matches!(
        subject.ty.value.unfold_to_builtin_type_name(),
        Some(sp!(_, BuiltinTypeName_::Vector))
    ) {
        compile_match_vector(context, subject, fringe, matrix)
    } else if subject.ty.value.unfold_to_builtin_type_name().is_some() {
        compile_match_literal(context, subject, fringe, matrix)
    } else if let Some((mident, datatype_name)) = subject
        .ty
        .value
        .unfold_to_type_name()
        .and_then(|sp!(_, name)| name.datatype_name())
    {
        let Some(tyargs) = subject.ty.value.type_arguments().cloned() else {
            context.add_diag(ice!((
                subject.var.loc,
                "Datatype match subject missing its (possibly empty) type argument list"
            )));
            return MatchTree::Failure;
        };

        match context.info.datatype_kind(&mident, &datatype_name) {
            DatatypeKind::Struct => compile_match_struct(
                context,
                subject,
                tyargs,
                fringe,
                matrix,
                mident,
                datatype_name,
            ),
            DatatypeKind::Enum => compile_enum_switch(
                context,
                subject,
                tyargs,
                fringe,
                matrix,
                mident,
                datatype_name,
            ),
        }
    } else {
        ice_assert!(
            context.reporter,
            context.env.has_errors(),
            subject.var.loc,
            "Constructor pattern against a subject with no inspectable structure"
        );
        MatchTree::Failure
    }
}

#[growing_stack]
fn compile_match_vector(
    context: &mut Context,
    subject: FringeEntry,
    fringe: VecDeque<FringeEntry>,
    matrix: PatternMatrix,
) -> MatchTree {
    let Some((ploc, elem_ty, _)) = matrix.first_vector_types(context) else {
        ice_assert!(
            context.reporter,
            context.env.has_errors(),
            subject.var.loc,
            "Vector switch column with no vector patterns"
        );
        return MatchTree::Failure;
    };

    let element_ty = sp(ploc, N::TypeInner::Ref(false, elem_ty.clone()).into());
    let mut subject_binders = vec![];
    let mut arms = vec![];
    for specialization in matrix.vector_specializations() {
        let elements = specialization
            .positions
            .iter()
            .map(|position| {
                let var = context.new_match_var("vector_element".to_string(), ploc);
                (
                    *position,
                    FringeEntry {
                        var,
                        ty: element_ty.clone(),
                    },
                )
            })
            .collect::<Vec<_>>();
        let arg_types = elements
            .iter()
            .map(|(_, entry)| &entry.ty)
            .collect::<Vec<_>>();
        let (mut new_binders, specialized) =
            matrix.specialize_vector(context, &specialization, arg_types);
        subject_binders.append(&mut new_binders);
        let inner_fringe = elements
            .iter()
            .map(|(_, entry)| entry.clone())
            .chain(fringe.clone())
            .collect();
        let tree = build_match_tree(context, inner_fringe, specialized);
        arms.push(VectorArm {
            length: specialization.length,
            elements: elements
                .into_iter()
                .map(|(position, entry)| (position, entry.var, entry.ty))
                .collect(),
            tree: Box::new(tree),
        });
    }

    MatchTree::vector_switch(subject, subject_binders, elem_ty, arms)
}

#[growing_stack]
fn compile_match_literal(
    context: &mut Context,
    subject: FringeEntry,
    fringe: VecDeque<FringeEntry>,
    matrix: PatternMatrix,
) -> MatchTree {
    let mut subject_binders = vec![];
    let lits = matrix.first_lits(context);
    ice_assert!(
        context.reporter,
        !lits.is_empty() || context.env.has_errors(),
        subject.var.loc,
        "Literal switch column with no literal patterns"
    );
    let mut arms = BTreeMap::new();

    for lit in lits {
        debug_print!(context.debug.match_specialization, ("lit specializing" => lit ; fmt));
        let (mut new_binders, inner_matrix) = matrix.specialize_literal(context, &lit);
        subject_binders.append(&mut new_binders);
        arms.insert(
            lit,
            Box::new(build_match_tree(context, fringe.clone(), inner_matrix)),
        );
    }

    let (mut new_binders, default) = matrix.specialize_default(context);
    subject_binders.append(&mut new_binders);
    let default_result = build_match_tree(context, fringe, default);

    MatchTree::literal_switch(subject, subject_binders, arms, default_result)
}

#[growing_stack]
fn compile_match_struct(
    context: &mut Context,
    subject: FringeEntry,
    tyargs: Vec<Type>,
    fringe: VecDeque<FringeEntry>,
    matrix: PatternMatrix,
    mident: ModuleIdent,
    datatype_name: DatatypeName,
) -> MatchTree {
    let Some(decl_fields) = context.info.struct_fields(&mident, &datatype_name) else {
        ice_assert!(
            context.reporter,
            context.env.has_errors(),
            subject.var.loc,
            "Native struct reached match compilation without a prior error"
        );
        return MatchTree::Failure;
    };
    let struct_ctors = matrix.first_struct_ctors(context);
    let (subject_binders, unpack) = if let Some((ploc, arg_types)) = struct_ctors {
        let fringe_binders = context.make_imm_ref_match_binders(decl_fields, ploc, arg_types);
        let fringe_exps = make_fringe_entries(&fringe_binders);
        let inner_fringe = fringe_exps.into_iter().chain(fringe.clone()).collect();

        let bind_tys = fringe_binders
            .iter()
            .map(|(_, _, ty)| ty)
            .collect::<Vec<_>>();
        let (subject_binders, inner_matrix) = matrix.specialize_struct(context, bind_tys);

        let unpack = StructUnpack::Unpack(
            fringe_binders,
            Box::new(build_match_tree(context, inner_fringe, inner_matrix)),
        );
        (subject_binders, unpack)
    } else {
        ice_assert!(
            context.reporter,
            context.env.has_errors(),
            subject.var.loc,
            "Struct match column with no struct pattern"
        );
        let (subject_binders, default_matrix) = matrix.specialize_default(context);
        let unpack =
            StructUnpack::Default(Box::new(build_match_tree(context, fringe, default_matrix)));
        (subject_binders, unpack)
    };

    MatchTree::struct_switch(subject, subject_binders, tyargs, unpack)
}

#[growing_stack]
fn compile_enum_switch(
    context: &mut Context,
    subject: FringeEntry,
    tyargs: Vec<Type>,
    fringe: VecDeque<FringeEntry>,
    matrix: PatternMatrix,
    mident: ModuleIdent,
    datatype_name: DatatypeName,
) -> MatchTree {
    let mut subject_binders = vec![];
    let mut unmatched_variants = context
        .info
        .enum_variants(&mident, &datatype_name)
        .into_iter()
        .collect::<BTreeSet<_>>();

    let ctors = matrix.first_variant_ctors(context);
    ice_assert!(
        context.reporter,
        !ctors.is_empty() || context.env.has_errors(),
        subject.var.loc,
        "Variant switch column with no variant patterns"
    );
    let mut arms = BTreeMap::new();

    for (ctor, (ploc, arg_types)) in ctors {
        unmatched_variants.remove(&ctor);
        let decl_fields = context
            .info
            .enum_variant_fields(&mident, &datatype_name, &ctor)
            .unwrap();
        let fringe_binders = context.make_imm_ref_match_binders(decl_fields, ploc, arg_types);
        let fringe_exps = make_fringe_entries(&fringe_binders);
        let inner_fringe = fringe_exps.into_iter().chain(fringe.clone()).collect();

        let bind_tys = fringe_binders
            .iter()
            .map(|(_, _, ty)| ty)
            .collect::<Vec<_>>();
        let (mut new_binders, inner_matrix) = matrix.specialize_variant(context, &ctor, bind_tys);
        subject_binders.append(&mut new_binders);

        arms.insert(
            ctor,
            (
                fringe_binders,
                Box::new(build_match_tree(context, inner_fringe, inner_matrix)),
            ),
        );
    }

    let (mut new_binders, default_matrix) = if unmatched_variants.is_empty() {
        let empty_pattern = PatternMatrix {
            tys: vec![],
            loc: matrix.loc,
            patterns: vec![],
        };
        (vec![], empty_pattern)
    } else {
        matrix.specialize_default(context)
    };
    subject_binders.append(&mut new_binders);

    let default = build_match_tree(context, fringe, default_matrix);
    MatchTree::enum_switch(subject, subject_binders, tyargs, arms, default)
}

fn make_fringe_entries(binders: &[(Field, Var, Type)]) -> VecDeque<FringeEntry> {
    binders
        .iter()
        .map(|(_, var, ty)| FringeEntry {
            var: *var,
            ty: ty.clone(),
        })
        .collect::<VecDeque<_>>()
}

//------------------------------------------------
// Result Construction
//------------------------------------------------

struct ResolutionContext<'ctxt, 'call> {
    hlir_context: &'call mut Context<'ctxt>,
    output_type: &'call Type,
    arms: &'call Vec<T::Exp>,
    arms_loc: Loc,
}

impl ResolutionContext<'_, '_> {
    fn arm(&self, index: usize) -> T::Exp {
        self.arms[index].clone()
    }

    fn arms_loc(&self) -> Loc {
        self.arms_loc
    }

    fn output_type(&self) -> Type {
        self.output_type.clone()
    }
}

#[growing_stack]
fn match_tree_to_exp(
    context: &mut ResolutionContext,
    init_subject: &FringeEntry,
    result: MatchTree,
) -> T::Exp {
    match result {
        MatchTree::Leaf(leaf) => make_leaf(context, init_subject, leaf),
        MatchTree::Failure => {
            ice_assert!(
                context.hlir_context.reporter,
                context.hlir_context.env.has_errors(),
                context.arms_loc,
                "Match failure reached match tree resolution without a prior error"
            );
            T::exp(
                context.output_type(),
                sp(context.arms_loc, T::UnannotatedExp_::UnresolvedError),
            )
        }
        MatchTree::Node(binding, node) => {
            let body_exp = match node {
                MatchNode::Continue(next) => match_tree_to_exp(context, init_subject, *next),
                MatchNode::Switch(switch) => {
                    match_switch_to_exp(context, init_subject, &binding.subject, switch)
                }
            };
            bind_subject_binders(context, binding, body_exp)
        }
    }
}

fn match_switch_to_exp(
    context: &mut ResolutionContext,
    init_subject: &FringeEntry,
    subject: &FringeEntry,
    switch: MatchSwitch,
) -> T::Exp {
    match switch {
        MatchSwitch::Vector { elem_ty, arms } => {
            vector_switch_to_exp(context, init_subject, subject, elem_ty, arms)
        }
        MatchSwitch::Enum {
            tyargs,
            mut arms,
            default,
        } => {
            let (m, e) = subject
                .ty
                .value
                .unfold_to_type_name()
                .and_then(|sp!(_, name)| name.datatype_name())
                .unwrap();

            let sorted_variants: Vec<VariantName> = context.hlir_context.info.enum_variants(&m, &e);
            let mut blocks = vec![];
            for v in sorted_variants {
                if let Some((unpack_fields, next)) = arms.remove(&v) {
                    let rest_result = match_tree_to_exp(context, init_subject, *next);
                    let unpack_block = make_match_variant_unpack(
                        context,
                        m,
                        e,
                        v,
                        tyargs.clone(),
                        unpack_fields,
                        subject.clone(),
                        rest_result,
                    );
                    blocks.push((v, unpack_block));
                } else {
                    let default_tree = (*default).clone();
                    let rest_result = match_tree_to_exp(context, init_subject, default_tree);
                    blocks.push((v, rest_result));
                }
            }
            let out_exp =
                T::UnannotatedExp_::VariantMatch(make_var_ref(subject.clone()), (m, e), blocks);
            T::exp(context.output_type(), sp(context.arms_loc(), out_exp))
        }
        MatchSwitch::Struct { tyargs, unpack } => {
            let (m, s) = subject
                .ty
                .value
                .unfold_to_type_name()
                .and_then(|sp!(_, name)| name.datatype_name())
                .unwrap();
            match unpack {
                StructUnpack::Default(next) => match_tree_to_exp(context, init_subject, *next),
                StructUnpack::Unpack(unpack_fields, next) => {
                    let rest_result = match_tree_to_exp(context, init_subject, *next);
                    make_match_struct_unpack(
                        context,
                        m,
                        s,
                        tyargs.clone(),
                        unpack_fields,
                        subject.clone(),
                        rest_result,
                    )
                }
            }
        }
        MatchSwitch::Literal {
            mut arms,
            default: _,
        } if matches!(
            subject.ty.value.unfold_to_builtin_type_name(),
            Some(sp!(_, BuiltinTypeName_::Bool))
        ) && arms.len() == 2 =>
        {
            // If the literal switch for a boolean is saturated, no default case.
            let lit_subject = make_match_lit(subject.clone());
            let true_arm = arms
                .remove(&sp(Loc::invalid(), Value_::Bool(true)))
                .unwrap();
            let false_arm = arms
                .remove(&sp(Loc::invalid(), Value_::Bool(false)))
                .unwrap();

            let true_arm = match_tree_to_exp(context, init_subject, *true_arm);
            let false_arm = match_tree_to_exp(context, init_subject, *false_arm);

            make_if_else_arm(context, lit_subject, true_arm, false_arm)
        }
        MatchSwitch::Literal { arms: map, default } => {
            let lit_subject = make_match_lit(subject.clone());

            let mut entries = map.into_iter().collect::<Vec<_>>();
            entries.sort_by(|(key1, _), (key2, _)| key1.cmp(key2));

            let else_work_result = (*default).clone();
            let mut out_exp = match_tree_to_exp(context, init_subject, else_work_result);

            for (key, next_tree) in entries.into_iter().rev() {
                let match_arm = match_tree_to_exp(context, init_subject, *next_tree);
                let test_exp = make_lit_test(lit_subject.clone(), key);
                out_exp = make_if_else_arm(context, test_exp, match_arm, out_exp);
            }
            out_exp
        }
    }
}

fn vector_switch_to_exp(
    context: &mut ResolutionContext,
    init_subject: &FringeEntry,
    subject: &FringeEntry,
    elem_ty: Type,
    arms: Vec<VectorArm>,
) -> T::Exp {
    let loc = subject.var.loc;
    let length_var = context
        .hlir_context
        .new_match_var("vector_length".to_string(), loc);
    let length_ty = Type_::u64(loc);
    let length = make_vector_module_call(
        context,
        loc,
        "length",
        vec![elem_ty.clone()],
        vec![*make_var_ref(subject.clone())],
        length_ty.clone(),
    );
    let length_binding = make_exp_binding(length_var, length_ty.clone(), length);

    let mut exact_arms = vec![];
    let mut longer_arm = None;
    for arm in arms {
        let VectorArm {
            length,
            elements,
            tree,
        } = arm;
        let branch = match_tree_to_exp(context, init_subject, *tree);
        let branch = bind_vector_elements(
            context, subject, &elem_ty, length_var, &length_ty, elements, branch,
        );
        match length {
            VectorLength::Exact(length) => exact_arms.push((length, branch)),
            VectorLength::LongerThan(_) => longer_arm = Some(branch),
        }
    }

    let mut result = longer_arm.expect("vector specialization has a longer arm");
    for (length, branch) in exact_arms.into_iter().rev() {
        let test = make_eq_test(
            loc,
            make_copy_exp(length_ty.clone(), length_var.loc, length_var),
            make_u64_exp(loc, length as u64),
        );
        result = make_if_else_arm(context, test, branch, result);
    }
    make_block(
        context.output_type(),
        loc,
        VecDeque::from([length_binding]),
        result,
    )
}

fn bind_vector_elements(
    context: &ResolutionContext,
    subject: &FringeEntry,
    elem_ty: &Type,
    length_var: Var,
    length_ty: &Type,
    elements: Vec<(VectorPosition, Var, Type)>,
    next: T::Exp,
) -> T::Exp {
    let mut bindings = VecDeque::new();
    for (position, var, ty) in elements {
        let loc = var.loc;
        let index = match position {
            VectorPosition::Front(index) => make_u64_exp(loc, index as u64),
            VectorPosition::Back(offset) => make_op_exp(
                loc,
                BinOp_::Sub,
                make_copy_exp(length_ty.clone(), length_var.loc, length_var),
                make_u64_exp(loc, offset as u64),
            ),
        };
        let borrow = make_vector_module_call(
            context,
            loc,
            "borrow",
            vec![elem_ty.clone()],
            vec![*make_var_ref(subject.clone()), index],
            ty.clone(),
        );
        bindings.push_back(make_exp_binding(var, ty, borrow));
    }
    make_block(context.output_type(), subject.var.loc, bindings, next)
}

fn make_block(
    output_type: Type,
    loc: Loc,
    mut statements: VecDeque<T::SequenceItem>,
    next: T::Exp,
) -> T::Exp {
    statements.push_back(sp(next.exp.loc, T::SequenceItem_::Seq(Box::new(next))));
    T::exp(
        output_type,
        sp(
            loc,
            T::UnannotatedExp_::Block((UseFuns::new(0), statements)),
        ),
    )
}

/// Binds the subject binders as imm-refs for subsequent matching and guard usage.
fn bind_subject_binders(
    context: &ResolutionContext,
    binding: MatchBindings,
    next: T::Exp,
) -> T::Exp {
    let MatchBindings {
        subject,
        subject_binders,
    } = binding;
    debug_assert!(matches!(
        subject.ty.value.inner(),
        N::TypeInner::Ref(false, _)
    ));
    let bindings = subject_binders
        .into_iter()
        .map(|(_mut, binder)| (binder, (Mutability::Imm, subject.clone())))
        .collect();
    make_copy_bindings(context, bindings, next)
}

fn make_leaf(
    context: &mut ResolutionContext,
    subject: &FringeEntry,
    mut leaf: Vec<ArmResult>,
) -> T::Exp {
    assert!(!leaf.is_empty(), "ICE empty leaf in matching");

    if leaf.len() == 1 {
        let last = leaf.pop().unwrap();
        ice_assert!(
            context.hlir_context.reporter,
            last.guard.is_none(),
            last.guard.unwrap().exp.loc,
            "Must have a non-guarded leaf"
        );
        let arm = make_arm(context, subject.clone(), last.arm);
        return make_copy_bindings(context, last.bindings, arm);
    }

    let last = leaf.pop().unwrap();
    ice_assert!(
        context.hlir_context.reporter,
        last.guard.is_none(),
        last.guard.unwrap().exp.loc,
        "Must have a non-guarded leaf"
    );
    let arm = make_arm(context, subject.clone(), last.arm);
    let mut out_exp = make_copy_bindings(context, last.bindings, arm);
    while let Some(arm) = leaf.pop() {
        ice_assert!(
            context.hlir_context.reporter,
            arm.guard.is_some(),
            arm.loc,
            "Expected a guard"
        );
        out_exp = make_guard_exp(context, subject, arm, out_exp);
    }
    out_exp
}

fn make_guard_exp(
    context: &mut ResolutionContext,
    subject: &FringeEntry,
    arm: ArmResult,
    cur_exp: T::Exp,
) -> T::Exp {
    let ArmResult {
        loc: _,
        bindings,
        guard,
        arm,
    } = arm;
    // Bindings in the guard are always immutable
    let bindings = bindings
        .into_iter()
        .map(|(x, (_mut, entry))| (x, (Mutability::Imm, entry)))
        .collect();
    let guard_arm = make_arm(context, subject.clone(), arm);
    let body = make_if_else_arm(context, *guard.unwrap(), guard_arm, cur_exp);
    make_copy_bindings(context, bindings, body)
}

fn make_arm(context: &mut ResolutionContext, subject: FringeEntry, arm: Arm) -> T::Exp {
    let arm_exp = context.arm(arm.index);
    make_arm_unpack(
        context,
        subject,
        arm.orig_pattern,
        &arm.rhs_binders,
        arm_exp,
    )
}

fn make_arm_unpack(
    context: &mut ResolutionContext,
    subject: FringeEntry,
    pattern: MatchPattern,
    rhs_binders: &BTreeSet<Var>,
    next: T::Exp,
) -> T::Exp {
    let ploc = pattern.pat.loc;
    let mut seq = VecDeque::new();

    let mut queue: VecDeque<(FringeEntry, MatchPattern)> = VecDeque::from([(subject, pattern)]);

    // TODO(cgswords): we can coalese patterns a bit here, but don't for now.
    while let Some((entry, pat)) = queue.pop_front() {
        let ploc = pat.pat.loc;
        match pat.pat.value {
            TP::Vector(elem_ty, prefix, rest, suffix) => {
                let (entries, statements) =
                    arm_vector_unpack(context, ploc, *elem_ty, prefix, rest, suffix, entry);
                for entry in entries.into_iter().rev() {
                    queue.push_front(entry);
                }
                seq.extend(statements);
            }
            TP::BorrowVector(mut_, elem_ty, prefix, rest, suffix) => {
                let (entries, statements) = arm_borrow_vector_unpack(
                    context,
                    ploc,
                    mut_,
                    *elem_ty,
                    prefix,
                    rest,
                    suffix,
                    entry,
                    rhs_binders,
                );
                for entry in entries.into_iter().rev() {
                    queue.push_front(entry);
                }
                seq.extend(statements);
            }
            TP::Variant(m, e, v, tys, fs) => {
                let Some((queue_entries, unpack)) =
                    arm_variant_unpack(context, None, ploc, m, e, tys, v, fs, entry)
                else {
                    context.hlir_context.add_diag(ice!((
                        ploc,
                        "Did not build an arm unpack for a value variant"
                    )));
                    continue;
                };
                for entry in queue_entries.into_iter().rev() {
                    queue.push_front(entry);
                }
                seq.push_back(unpack);
            }
            TP::BorrowVariant(mut_, m, e, v, tys, fs) => {
                let Some((queue_entries, unpack)) =
                    arm_variant_unpack(context, Some(mut_), ploc, m, e, tys, v, fs, entry)
                else {
                    continue;
                };
                for entry in queue_entries.into_iter().rev() {
                    queue.push_front(entry);
                }
                seq.push_back(unpack);
            }
            TP::Struct(m, s, tys, fs) => {
                let Some((queue_entries, unpack)) =
                    arm_struct_unpack(context, None, ploc, m, s, tys, fs, entry)
                else {
                    context.hlir_context.add_diag(ice!((
                        ploc,
                        "Did not build an arm unpack for a value struct"
                    )));
                    continue;
                };
                for entry in queue_entries.into_iter().rev() {
                    queue.push_front(entry);
                }
                seq.push_back(unpack);
            }
            TP::BorrowStruct(mut_, m, s, tys, fs) => {
                let Some((queue_entries, unpack)) =
                    arm_struct_unpack(context, Some(mut_), ploc, m, s, tys, fs, entry)
                else {
                    continue;
                };
                for entry in queue_entries.into_iter().rev() {
                    queue.push_front(entry);
                }
                seq.push_back(unpack);
            }
            TP::Literal(_) => (),
            TP::Binder(mut_, x) if rhs_binders.contains(&x) => {
                seq.push_back(make_move_binding(x, mut_, entry.ty.clone(), entry))
            }
            TP::Binder(_, _) => (),
            TP::Wildcard => (),
            TP::At(x, inner) => {
                // See comment in typing/translate.rs at pattern typing for more information.
                let x_in_rhs_binders = rhs_binders.contains(&x);
                let inner_has_rhs_binders = match_pattern_has_binders(&inner, rhs_binders);
                match (x_in_rhs_binders, inner_has_rhs_binders) {
                    // make a copy of the value (or ref) and do both sides
                    (true, true) => {
                        let bind_entry = entry.clone();
                        seq.push_back(make_copy_binding(
                            x,
                            Mutability::Imm,
                            bind_entry.ty.clone(),
                            bind_entry,
                        ));
                        queue.push_front((entry, *inner));
                    }
                    // no unpack needed, just move the value to the x
                    (true, false) => seq.push_back(make_move_binding(
                        x,
                        Mutability::Imm,
                        entry.ty.clone(),
                        entry,
                    )),
                    // we need to unpack either way, handling wildcards and the like
                    (false, _) => queue.push_front((entry, *inner)),
                }
            }
            TP::ErrorPat => (),
            TP::Constant(_, _) | TP::Or(_, _) => unreachable!(),
        }
    }

    let nloc = next.exp.loc;
    seq.push_back(sp(nloc, T::SequenceItem_::Seq(Box::new(next))));

    let body = T::UnannotatedExp_::Block((UseFuns::new(0), seq));
    T::exp(context.output_type(), sp(ploc, body))
}

fn match_pattern_has_binders(pat: &T::MatchPattern, rhs_binders: &BTreeSet<Var>) -> bool {
    match &pat.pat.value {
        TP::Binder(_, x) => rhs_binders.contains(x),
        TP::Vector(_, prefix, rest, suffix) | TP::BorrowVector(_, _, prefix, rest, suffix) => {
            prefix
                .iter()
                .chain(suffix)
                .any(|pat| match_pattern_has_binders(pat, rhs_binders))
                || matches!(
                    rest,
                    Some(T::VectorRest::Binder(_, var)) if rhs_binders.contains(var)
                )
        }
        TP::At(x, inner) => {
            rhs_binders.contains(x) || match_pattern_has_binders(inner, rhs_binders)
        }
        TP::Variant(_, _, _, _, fields) | TP::BorrowVariant(_, _, _, _, _, fields) => fields
            .iter()
            .any(|(_, _, (_, (_, pat)))| match_pattern_has_binders(pat, rhs_binders)),
        TP::Struct(_, _, _, fields) | TP::BorrowStruct(_, _, _, _, fields) => fields
            .iter()
            .any(|(_, _, (_, (_, pat)))| match_pattern_has_binders(pat, rhs_binders)),
        TP::Literal(_) => false,
        TP::Wildcard => false,
        TP::ErrorPat => false,
        TP::Constant(_, _) | TP::Or(_, _) => unreachable!(),
    }
}

fn arm_vector_unpack(
    context: &mut ResolutionContext,
    pat_loc: Loc,
    elem_ty: Type,
    prefix: Vec<MatchPattern>,
    rest: Option<T::VectorRest>,
    suffix: Vec<MatchPattern>,
    subject: FringeEntry,
) -> (Vec<(FringeEntry, MatchPattern)>, VecDeque<T::SequenceItem>) {
    let vector_ty = subject.ty.clone();
    let mut rest = rest.map(|rest| {
        let loc = match &rest {
            T::VectorRest::Wildcard(loc) => *loc,
            T::VectorRest::Binder(_, var) => var.loc,
        };
        let pat = match rest {
            T::VectorRest::Wildcard(_) => TP::Wildcard,
            T::VectorRest::Binder(mut_, var) => TP::Binder(mut_, var),
        };
        Box::new(T::pat(vector_ty.clone(), sp(loc, pat)))
    });
    let prefix_len = prefix.len();
    let suffix_len = suffix.len();
    if prefix_len == 0
        && suffix_len == 0
        && let Some(rest) = rest.take()
    {
        return (vec![(subject, *rest)], VecDeque::new());
    }

    let mut statements = VecDeque::new();
    let (working, rest_entry) = if rest.is_some() {
        let length_var = context
            .hlir_context
            .new_match_var("vector_length".to_string(), pat_loc);
        let length_ty = Type_::u64(pat_loc);
        let length = make_vector_module_call(
            context,
            pat_loc,
            "length",
            vec![elem_ty.clone()],
            vec![*make_var_ref(subject.clone())],
            length_ty.clone(),
        );
        statements.push_back(make_exp_binding(length_var, length_ty.clone(), length));

        let rest_var = context
            .hlir_context
            .new_match_var("vector_rest".to_string(), pat_loc);
        let empty_args = T::explist(pat_loc, vec![]);
        let empty = T::exp(
            vector_ty.clone(),
            sp(
                pat_loc,
                T::UnannotatedExp_::Vector(
                    pat_loc,
                    0,
                    Box::new(elem_ty.clone()),
                    Box::new(empty_args),
                ),
            ),
        );
        let end = make_op_exp(
            pat_loc,
            BinOp_::Sub,
            make_copy_exp(length_ty, length_var.loc, length_var),
            make_u64_exp(pat_loc, suffix_len as u64),
        );
        let replace = make_vector_module_call(
            context,
            pat_loc,
            "replace_range",
            vec![elem_ty.clone()],
            vec![
                *make_mut_var_ref(subject.clone()),
                make_u64_exp(pat_loc, prefix_len as u64),
                end,
                empty,
            ],
            vector_ty.clone(),
        );
        statements.push_back(make_mut_exp_binding(rest_var, vector_ty.clone(), replace));
        (
            subject,
            Some(FringeEntry {
                var: rest_var,
                ty: vector_ty.clone(),
            }),
        )
    } else {
        (subject, None)
    };

    let mut fixed_entries = vec![];
    for pat in prefix.into_iter().chain(suffix).rev() {
        let var = context
            .hlir_context
            .new_match_var("vector_element".to_string(), pat.pat.loc);
        let pop = make_vector_module_call(
            context,
            pat.pat.loc,
            "pop_back",
            vec![elem_ty.clone()],
            vec![*make_mut_var_ref(working.clone())],
            elem_ty.clone(),
        );
        statements.push_back(make_mut_exp_binding(var, elem_ty.clone(), pop));
        fixed_entries.push((
            FringeEntry {
                var,
                ty: elem_ty.clone(),
            },
            pat,
        ));
    }
    fixed_entries.reverse();

    let destroy = make_vector_module_call(
        context,
        pat_loc,
        "destroy_empty",
        vec![elem_ty],
        vec![working.into_move_exp()],
        sp(pat_loc, N::UNIT_TYPE.clone()),
    );
    statements.push_back(sp(pat_loc, T::SequenceItem_::Seq(Box::new(destroy))));

    let mut entries = fixed_entries;
    if let (Some(entry), Some(rest)) = (rest_entry, rest) {
        entries.insert(prefix_len, (entry, *rest));
    }
    (entries, statements)
}

fn arm_borrow_vector_unpack(
    context: &mut ResolutionContext,
    pat_loc: Loc,
    mut_: bool,
    elem_ty: Type,
    prefix: Vec<MatchPattern>,
    rest: Option<T::VectorRest>,
    suffix: Vec<MatchPattern>,
    subject: FringeEntry,
    rhs_binders: &BTreeSet<Var>,
) -> (Vec<(FringeEntry, MatchPattern)>, VecDeque<T::SequenceItem>) {
    if matches!(rest, Some(T::VectorRest::Binder(_, _))) {
        context.hlir_context.add_diag(ice!((
            pat_loc,
            "Captured rest pattern for a borrowed vector reached match lowering"
        )));
    }

    let prefix_len = prefix.len();
    let suffix_len = suffix.len();
    let mut entries = vec![];
    let mut statements = VecDeque::new();
    let length_entry = if suffix_len == 0 {
        None
    } else {
        let var = context
            .hlir_context
            .new_match_var("vector_length".to_string(), pat_loc);
        let ty = Type_::u64(pat_loc);
        let length = make_vector_module_call(
            context,
            pat_loc,
            "length",
            vec![elem_ty.clone()],
            vec![*make_var_ref(subject.clone())],
            ty.clone(),
        );
        statements.push_back(make_exp_binding(var, ty.clone(), length));
        Some((var, ty))
    };

    for (index, pat) in prefix.into_iter().chain(suffix).enumerate() {
        if !match_pattern_has_binders(&pat, rhs_binders) {
            continue;
        }
        let var = context
            .hlir_context
            .new_match_var("vector_element".to_string(), pat.pat.loc);
        let ref_ty = sp(pat.pat.loc, N::TypeInner::Ref(mut_, elem_ty.clone()).into());
        let fixed_index = if index < prefix_len {
            make_u64_exp(pat.pat.loc, index as u64)
        } else {
            let (length_var, length_ty) = length_entry.clone().unwrap();
            make_op_exp(
                pat.pat.loc,
                BinOp_::Sub,
                make_copy_exp(length_ty, length_var.loc, length_var),
                make_u64_exp(pat.pat.loc, (suffix_len - (index - prefix_len)) as u64),
            )
        };
        let (function, vector_arg) = if mut_ {
            ("borrow_mut", make_mut_ref_arg(subject.clone()))
        } else {
            ("borrow", make_var_ref(subject.clone()))
        };
        let borrow = make_vector_module_call(
            context,
            pat.pat.loc,
            function,
            vec![elem_ty.clone()],
            vec![*vector_arg, fixed_index],
            ref_ty.clone(),
        );
        statements.push_back(make_exp_binding(var, ref_ty.clone(), borrow));
        entries.push((FringeEntry { var, ty: ref_ty }, pat));
    }
    (entries, statements)
}

fn arm_variant_unpack(
    context: &mut ResolutionContext,
    mut_ref: Option<bool>,
    pat_loc: Loc,
    mident: ModuleIdent,
    enum_: DatatypeName,
    tyargs: Vec<Type>,
    variant: VariantName,
    fields: Fields<(Type, MatchPattern)>,
    rhs: FringeEntry,
) -> Option<(Vec<(FringeEntry, MatchPattern)>, T::SequenceItem)> {
    let all_wild = fields
        .iter()
        .all(|(_, _, (_, (_, pat)))| matches!(pat.pat.value, TP::Wildcard))
        || fields.is_empty();
    // If we are  matching a  ref with no fields under it, we aren't going to drop so
    // we just continue on.
    if all_wild && mut_ref.is_some() {
        return None;
    }

    let (queue_entries, fields) =
        make_arm_variant_unpack_fields(context, mut_ref, pat_loc, mident, enum_, variant, fields);
    let unpack = make_arm_variant_unpack_stmt(mut_ref, mident, enum_, variant, tyargs, fields, rhs);
    Some((queue_entries, unpack))
}

fn arm_struct_unpack(
    context: &mut ResolutionContext,
    mut_ref: Option<bool>,
    pat_loc: Loc,
    mident: ModuleIdent,
    struct_: DatatypeName,
    tyargs: Vec<Type>,
    fields: Fields<(Type, MatchPattern)>,
    rhs: FringeEntry,
) -> Option<(Vec<(FringeEntry, MatchPattern)>, T::SequenceItem)> {
    let all_wild = fields
        .iter()
        .all(|(_, _, (_, (_, pat)))| matches!(pat.pat.value, TP::Wildcard))
        || fields.is_empty();
    // If we are  matching a  ref with no fields under it, we aren't going to drop so
    // we just continue on.
    if all_wild && mut_ref.is_some() {
        return None;
    }

    let (queue_entries, fields) =
        make_arm_struct_unpack_fields(context, mut_ref, pat_loc, mident, struct_, fields)?;
    let unpack = make_arm_struct_unpack_stmt(mut_ref, mident, struct_, tyargs, fields, rhs);
    Some((queue_entries, unpack))
}

//------------------------------------------------
// Unpack Field Builders
//------------------------------------------------

fn make_arm_variant_unpack_fields(
    context: &mut ResolutionContext,
    mut_ref: Option<bool>,
    pat_loc: Loc,
    mident: ModuleIdent,
    enum_: DatatypeName,
    variant: VariantName,
    fields: Fields<(Type, MatchPattern)>,
) -> (Vec<(FringeEntry, MatchPattern)>, Vec<(Field, Var, Type)>) {
    let field_pats = fields.clone().map(|_key, (ndx, (_, pat))| (ndx, pat));

    let decl_fields = context
        .hlir_context
        .info
        .enum_variant_fields(&mident, &enum_, &variant)
        .unwrap();

    let field_tys = {
        let field_tys = fields.map(|_key, (ndx, (ty, _))| (ndx, ty));
        if let Some(mut_) = mut_ref {
            field_tys.map(|_field, (ndx, sp!(loc, ty))| {
                (
                    ndx,
                    sp(
                        loc,
                        N::TypeInner::Ref(mut_, sp(loc, ty.base_type_())).into(),
                    ),
                )
            })
        } else {
            field_tys
        }
    };
    let fringe_binders =
        context
            .hlir_context
            .make_unpack_binders(decl_fields.clone(), pat_loc, field_tys);
    let fringe_exps = make_fringe_entries(&fringe_binders);

    let ordered_pats = order_fields_by_decl(context.hlir_context, decl_fields, field_pats);

    let mut unpack_fields: Vec<(Field, Var, Type)> = vec![];
    assert!(fringe_exps.len() == ordered_pats.len());
    for (fringe_exp, (_, field, _)) in fringe_exps.iter().zip(ordered_pats.iter()) {
        unpack_fields.push((*field, fringe_exp.var, fringe_exp.ty.clone()));
    }
    let queue_entries = fringe_exps
        .into_iter()
        .zip(
            ordered_pats
                .into_iter()
                .map(|(_, _, ordered_pat)| ordered_pat),
        )
        .collect::<Vec<_>>();

    (queue_entries, unpack_fields)
}

fn make_arm_struct_unpack_fields(
    context: &mut ResolutionContext,
    mut_ref: Option<bool>,
    pat_loc: Loc,
    mident: ModuleIdent,
    struct_: DatatypeName,
    fields: Fields<(Type, MatchPattern)>,
) -> Option<(Vec<(FringeEntry, MatchPattern)>, Vec<(Field, Var, Type)>)> {
    let field_pats = fields.clone().map(|_key, (ndx, (_, pat))| (ndx, pat));
    let Some(decl_fields) = context.hlir_context.info.struct_fields(&mident, &struct_) else {
        ice_assert!(
            context.hlir_context.reporter,
            context.hlir_context.env.has_errors(),
            pat_loc,
            "Native struct reached match arm compilation without a prior error"
        );
        return None;
    };

    let field_tys = {
        let field_tys = fields.map(|_key, (ndx, (ty, _))| (ndx, ty));
        if let Some(mut_) = mut_ref {
            field_tys.map(|_field, (ndx, sp!(loc, ty))| {
                (
                    ndx,
                    sp(
                        loc,
                        N::TypeInner::Ref(mut_, sp(loc, ty.base_type_())).into(),
                    ),
                )
            })
        } else {
            field_tys
        }
    };
    let fringe_binders =
        context
            .hlir_context
            .make_unpack_binders(decl_fields.clone(), pat_loc, field_tys);
    let fringe_exps = make_fringe_entries(&fringe_binders);

    let ordered_pats = order_fields_by_decl(context.hlir_context, decl_fields, field_pats);

    let mut unpack_fields: Vec<(Field, Var, Type)> = vec![];
    assert!(fringe_exps.len() == ordered_pats.len());
    for (fringe_exp, (_, field, _)) in fringe_exps.iter().zip(ordered_pats.iter()) {
        unpack_fields.push((*field, fringe_exp.var, fringe_exp.ty.clone()));
    }
    let queue_entries = fringe_exps
        .into_iter()
        .zip(
            ordered_pats
                .into_iter()
                .map(|(_, _, ordered_pat)| ordered_pat),
        )
        .collect::<Vec<_>>();

    Some((queue_entries, unpack_fields))
}

//------------------------------------------------
// Expression Creation Helpers
//------------------------------------------------

fn make_u64_exp(loc: Loc, value: u64) -> T::Exp {
    T::exp(
        Type_::u64(loc),
        sp(loc, T::UnannotatedExp_::Value(sp(loc, Value_::U64(value)))),
    )
}

fn make_op_exp(loc: Loc, op: BinOp_, lhs: T::Exp, rhs: T::Exp) -> T::Exp {
    T::exp(
        Type_::u64(loc),
        sp(
            loc,
            T::UnannotatedExp_::BinopExp(
                Box::new(lhs),
                sp(loc, op),
                Box::new(Type_::u64(loc)),
                Box::new(rhs),
            ),
        ),
    )
}

fn make_vector_module_call(
    context: &ResolutionContext,
    loc: Loc,
    function: &str,
    type_arguments: Vec<Type>,
    arguments: Vec<T::Exp>,
    return_type: Type,
) -> T::Exp {
    let module = *context
        .hlir_context
        .env
        .primitive_definer(BuiltinTypeName_::Vector)
        .expect("vector primitive definer must exist");
    let parameter_types = arguments.iter().map(|arg| arg.ty.clone()).collect();
    let call = T::ModuleCall {
        module,
        name: FunctionName(sp(loc, Symbol::from(function))),
        type_arguments,
        arguments: Box::new(T::explist(loc, arguments)),
        parameter_types,
        method_name: None,
    };
    T::exp(
        return_type,
        sp(loc, T::UnannotatedExp_::ModuleCall(Box::new(call))),
    )
}

fn make_exp_binding(lhs: Var, ty: Type, rhs: T::Exp) -> T::SequenceItem {
    make_exp_binding_(lhs, Mutability::Imm, ty, rhs)
}

fn make_mut_exp_binding(lhs: Var, ty: Type, rhs: T::Exp) -> T::SequenceItem {
    make_exp_binding_(lhs, Mutability::Mut(lhs.loc), ty, rhs)
}

fn make_exp_binding_(lhs: Var, mut_: Mutability, ty: Type, rhs: T::Exp) -> T::SequenceItem {
    let loc = lhs.loc;
    sp(
        loc,
        T::SequenceItem_::Bind(
            sp(loc, vec![make_lvalue(lhs, mut_, ty.clone())]),
            vec![Some(ty)],
            Box::new(rhs),
        ),
    )
}

fn make_mut_var_ref(subject: FringeEntry) -> Box<T::Exp> {
    let FringeEntry { var, ty, .. } = subject;
    debug_assert!(ty.value.is_ref().is_none());
    let loc = var.loc;
    let ref_ty = sp(loc, N::TypeInner::Ref(true, ty).into());
    Box::new(T::exp(
        ref_ty,
        sp(loc, T::UnannotatedExp_::BorrowLocal(true, var)),
    ))
}

fn make_mut_ref_arg(subject: FringeEntry) -> Box<T::Exp> {
    let FringeEntry { var, ty, .. } = subject;
    assert!(matches!(ty.value.inner(), N::TypeInner::Ref(true, _)));
    Box::new(make_copy_exp(ty, var.loc, var))
}

fn make_var_ref(subject: FringeEntry) -> Box<T::Exp> {
    let FringeEntry { var, ty, .. } = subject;
    match ty.value.inner() {
        N::TypeInner::Ref(false, _) => {
            let loc = var.loc;
            Box::new(make_copy_exp(ty, loc, var))
        }
        N::TypeInner::Ref(true, inner) => {
            // NB(cswords): we freeze the mut ref at the non-mut ref type.
            let loc = var.loc;
            let ref_ty = sp(loc, N::TypeInner::Ref(true, inner.clone()).into());
            let freeze_arg = make_copy_exp(ref_ty, loc, var);
            let freeze_ty = sp(loc, N::TypeInner::Ref(false, inner.clone()).into());
            Box::new(make_freeze_exp(freeze_ty, loc, freeze_arg))
        }
        _ => {
            // NB(cswords): we borrow the local
            let loc = var.loc;
            let ref_ty = sp(loc, N::TypeInner::Ref(false, ty).into());
            let borrow_exp = T::UnannotatedExp_::BorrowLocal(false, var);
            Box::new(T::exp(ref_ty, sp(loc, borrow_exp)))
        }
    }
}

// Performs an unpack for the purpose of matching, where we are matching against an imm. ref.
fn make_match_variant_unpack(
    context: &ResolutionContext,
    mident: ModuleIdent,
    enum_: DatatypeName,
    variant: VariantName,
    tyargs: Vec<Type>,
    fields: Vec<(Field, Var, Type)>,
    rhs: FringeEntry,
    next: T::Exp,
) -> T::Exp {
    assert!(matches!(rhs.ty.value.inner(), N::TypeInner::Ref(false, _)));
    let mut seq = VecDeque::new();

    let rhs_loc = rhs.var.loc;
    let mut lvalue_fields: Fields<(Type, T::LValue)> = UniqueMap::new();

    for (ndx, (field_name, var, ty)) in fields.into_iter().enumerate() {
        assert!(ty.value.is_ref().is_some());
        let var_lvalue = make_lvalue(var, Mutability::Imm, ty.clone());
        let lhs_ty = sp(ty.loc, ty.value.base_type_());
        lvalue_fields
            .add(field_name, (ndx, (lhs_ty, var_lvalue)))
            .unwrap();
    }

    let unpack_lvalue = sp(
        rhs_loc,
        T::LValue_::BorrowUnpackVariant(false, mident, enum_, variant, tyargs, lvalue_fields),
    );

    let FringeEntry { var, ty, .. } = rhs;
    let rhs = Box::new(make_copy_exp(ty.clone(), var.loc, var));
    let binder = T::SequenceItem_::Bind(sp(rhs_loc, vec![unpack_lvalue]), vec![Some(ty)], rhs);
    seq.push_back(sp(rhs_loc, binder));

    let eloc = next.exp.loc;
    seq.push_back(sp(eloc, T::SequenceItem_::Seq(Box::new(next))));

    let exp_value = sp(eloc, T::UnannotatedExp_::Block((UseFuns::new(0), seq)));
    T::exp(context.output_type(), exp_value)
}

// Performs a struct unpack for the purpose of matching, where we are matching against an imm. ref.
fn make_match_struct_unpack(
    context: &ResolutionContext,
    mident: ModuleIdent,
    struct_: DatatypeName,
    tyargs: Vec<Type>,
    fields: Vec<(Field, Var, Type)>,
    rhs: FringeEntry,
    next: T::Exp,
) -> T::Exp {
    assert!(matches!(rhs.ty.value.inner(), N::TypeInner::Ref(false, _)));
    let mut seq = VecDeque::new();

    let rhs_loc = rhs.var.loc;
    let mut lvalue_fields: Fields<(Type, T::LValue)> = UniqueMap::new();

    for (ndx, (field_name, var, ty)) in fields.into_iter().enumerate() {
        assert!(ty.value.is_ref().is_some());
        let var_lvalue = make_lvalue(var, Mutability::Imm, ty.clone());
        let lhs_ty = sp(ty.loc, ty.value.base_type_());
        lvalue_fields
            .add(field_name, (ndx, (lhs_ty, var_lvalue)))
            .unwrap();
    }

    let unpack_lvalue = sp(
        rhs_loc,
        T::LValue_::BorrowUnpack(false, mident, struct_, tyargs, lvalue_fields),
    );

    let FringeEntry { var, ty, .. } = rhs;
    let rhs = Box::new(make_copy_exp(ty.clone(), var.loc, var));
    let binder = T::SequenceItem_::Bind(sp(rhs_loc, vec![unpack_lvalue]), vec![Some(ty)], rhs);
    seq.push_back(sp(rhs_loc, binder));

    let eloc = next.exp.loc;
    seq.push_back(sp(eloc, T::SequenceItem_::Seq(Box::new(next))));

    let exp_value = sp(eloc, T::UnannotatedExp_::Block((UseFuns::new(0), seq)));
    T::exp(context.output_type(), exp_value)
}

fn make_arm_variant_unpack_stmt(
    mut_ref: Option<bool>,
    mident: ModuleIdent,
    enum_: DatatypeName,
    variant: VariantName,
    tyargs: Vec<Type>,
    fields: Vec<(Field, Var, Type)>,
    rhs: FringeEntry,
) -> T::SequenceItem {
    let rhs_loc = rhs.var.loc;
    let mut lvalue_fields: Fields<(Type, T::LValue)> = UniqueMap::new();

    for (ndx, (field_name, var, ty)) in fields.into_iter().enumerate() {
        let var_lvalue = make_lvalue(var, Mutability::Imm, ty.clone());
        let lhs_ty = sp(ty.loc, ty.value.base_type_());
        lvalue_fields
            .add(field_name, (ndx, (lhs_ty, var_lvalue)))
            .unwrap();
    }

    let unpack_lvalue_ = if let Some(mut_) = mut_ref {
        T::LValue_::BorrowUnpackVariant(mut_, mident, enum_, variant, tyargs, lvalue_fields)
    } else {
        T::LValue_::UnpackVariant(mident, enum_, variant, tyargs, lvalue_fields)
    };
    let rhs_ty = rhs.ty.clone();
    let rhs: Box<T::Exp> = Box::new(rhs.into_move_exp());
    let binder = T::SequenceItem_::Bind(
        sp(rhs_loc, vec![sp(rhs_loc, unpack_lvalue_)]),
        vec![Some(rhs_ty)],
        rhs,
    );
    sp(rhs_loc, binder)
}

fn make_arm_struct_unpack_stmt(
    mut_ref: Option<bool>,
    mident: ModuleIdent,
    struct_: DatatypeName,
    tyargs: Vec<Type>,
    fields: Vec<(Field, Var, Type)>,
    rhs: FringeEntry,
) -> T::SequenceItem {
    let rhs_loc = rhs.var.loc;
    let mut lvalue_fields: Fields<(Type, T::LValue)> = UniqueMap::new();

    for (ndx, (field_name, var, ty)) in fields.into_iter().enumerate() {
        let var_lvalue = make_lvalue(var, Mutability::Imm, ty.clone());
        let lhs_ty = sp(ty.loc, ty.value.base_type_());
        lvalue_fields
            .add(field_name, (ndx, (lhs_ty, var_lvalue)))
            .unwrap();
    }

    let unpack_lvalue_ = if let Some(mut_) = mut_ref {
        T::LValue_::BorrowUnpack(mut_, mident, struct_, tyargs, lvalue_fields)
    } else {
        T::LValue_::Unpack(mident, struct_, tyargs, lvalue_fields)
    };
    let rhs_ty = rhs.ty.clone();
    let rhs: Box<T::Exp> = Box::new(rhs.into_move_exp());
    let binder = T::SequenceItem_::Bind(
        sp(rhs_loc, vec![sp(rhs_loc, unpack_lvalue_)]),
        vec![Some(rhs_ty)],
        rhs,
    );
    sp(rhs_loc, binder)
}

fn make_match_lit(subject: FringeEntry) -> T::Exp {
    let FringeEntry { var, ty, .. } = subject;
    let sp!(ty_loc, ty_) = ty;
    match ty_.inner() {
        N::TypeInner::Ref(false, inner) => {
            let loc = var.loc;
            let copy_exp = make_copy_exp(
                sp(ty_loc, N::TypeInner::Ref(false, inner.clone()).into()),
                loc,
                var,
            );
            make_deref_exp(inner.clone(), loc, copy_exp)
        }
        N::TypeInner::Ref(true, inner) => {
            let loc = var.loc;

            // NB(cswords): we now freeze the mut ref at the non-mut ref type.
            let ref_ty = sp(loc, N::TypeInner::Ref(true, inner.clone()).into());
            let freeze_arg = make_copy_exp(ref_ty, loc, var);
            let freeze_ty = sp(loc, N::TypeInner::Ref(false, inner.clone()).into());
            let frozen_exp = make_freeze_exp(freeze_ty, loc, freeze_arg);
            make_deref_exp(inner.clone(), loc, frozen_exp)
        }
        _ty => unreachable!(),
    }
}

fn make_copy_bindings(context: &ResolutionContext, bindings: PatBindings, next: T::Exp) -> T::Exp {
    make_bindings(context, bindings, next, true)
}

fn make_bindings(
    context: &ResolutionContext,
    bindings: PatBindings,
    next: T::Exp,
    as_copy: bool,
) -> T::Exp {
    let eloc = next.exp.loc;
    let mut seq = VecDeque::new();
    for (lhs, (mut_, rhs)) in bindings {
        let binding = if as_copy {
            make_copy_binding(lhs, mut_, rhs.ty.clone(), rhs)
        } else {
            make_move_binding(lhs, mut_, rhs.ty.clone(), rhs)
        };
        seq.push_back(binding);
    }
    seq.push_back(sp(eloc, T::SequenceItem_::Seq(Box::new(next))));
    let exp_value = sp(eloc, T::UnannotatedExp_::Block((UseFuns::new(0), seq)));
    T::exp(context.output_type(), exp_value)
}

fn make_lvalue(lhs: Var, mut_: Mutability, ty: Type) -> T::LValue {
    let lhs_loc = lhs.loc;
    let lhs_var = T::LValue_::Var {
        var: lhs,
        ty: Box::new(ty.clone()),
        mut_: Some(mut_),
        unused_binding: false,
    };
    sp(lhs_loc, lhs_var)
}

fn make_move_binding(lhs: Var, mut_: Mutability, ty: Type, rhs: FringeEntry) -> T::SequenceItem {
    let lhs_loc = lhs.loc;
    let lhs_lvalue = make_lvalue(lhs, mut_, ty.clone());
    let binder = T::SequenceItem_::Bind(
        sp(lhs_loc, vec![lhs_lvalue]),
        vec![Some(ty)],
        Box::new(rhs.into_move_exp()),
    );
    sp(lhs_loc, binder)
}

fn make_copy_binding(lhs: Var, mut_: Mutability, ty: Type, rhs: FringeEntry) -> T::SequenceItem {
    let lhs_loc = lhs.loc;
    let lhs_lvalue = make_lvalue(lhs, mut_, ty.clone());
    let binder = T::SequenceItem_::Bind(
        sp(lhs_loc, vec![lhs_lvalue]),
        vec![Some(ty.clone())],
        Box::new(make_copy_exp(ty, rhs.var.loc, rhs.var)),
    );
    sp(lhs_loc, binder)
}

fn make_lit_test(lit_exp: T::Exp, value: Value) -> T::Exp {
    let loc = value.loc;
    let value_exp = T::exp(
        lit_exp.ty.clone(),
        sp(loc, T::UnannotatedExp_::Value(value)),
    );
    make_eq_test(loc, lit_exp, value_exp)
}

fn make_if_else_arm(
    context: &ResolutionContext,
    test: T::Exp,
    conseq: T::Exp,
    alt: T::Exp,
) -> T::Exp {
    // FIXME: this span is woefully wrong
    let loc = test.exp.loc;
    T::exp(
        context.output_type(),
        sp(
            loc,
            T::UnannotatedExp_::IfElse(Box::new(test), Box::new(conseq), Some(Box::new(alt))),
        ),
    )
}

fn make_copy_exp(ty: Type, loc: Loc, var: Var) -> T::Exp {
    let exp_ = T::UnannotatedExp_::Copy {
        var,
        from_user: false,
    };
    T::exp(ty, sp(loc, exp_))
}

fn make_freeze_exp(ty: Type, loc: Loc, arg: T::Exp) -> T::Exp {
    let freeze_fn = Box::new(sp(loc, T::BuiltinFunction_::Freeze(ty.clone())));
    let freeze_exp = T::UnannotatedExp_::Builtin(freeze_fn, Box::new(arg));
    T::exp(ty, sp(loc, freeze_exp))
}

fn make_deref_exp(ty: Type, loc: Loc, arg: T::Exp) -> T::Exp {
    let deref_exp = T::UnannotatedExp_::Dereference(Box::new(arg));
    T::exp(ty, sp(loc, deref_exp))
}

//**************************************************************************************************
// Debug Print
//**************************************************************************************************

impl AstDebug for PatternMatrix {
    fn ast_debug(&self, w: &mut AstWriter) {
        for arm in &self.patterns {
            let PatternArm {
                pats: pat,
                guard,
                arm,
            } = arm;
            w.write("    { ");
            w.comma(pat, |w, p| p.ast_debug(w));
            w.write(" } =>");
            if let Some(guard) = guard {
                w.write(" if ");
                guard.ast_debug(w);
            }
            w.write(" [");
            w.write(format!("] arm {}\n", arm.index));
        }
    }
}

impl AstDebug for FringeEntry {
    fn ast_debug(&self, w: &mut AstWriter) {
        w.write(format!("{:?} : ", self.var));
        self.ty.ast_debug(w);
    }
}
