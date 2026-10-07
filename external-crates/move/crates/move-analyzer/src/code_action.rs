// Copyright (c) The Move Contributors
// SPDX-License-Identifier: Apache-2.0

use crate::{
    completions::utils::{
        addr_to_ide_string, all_mod_enums_to_import, all_mod_functions_to_import,
        all_mod_structs_to_import, auto_import_text_edit, compute_cursor, import_insertion_info,
        module_import_info,
    },
    context::Context,
    symbols::{
        Symbols,
        compilation::{CachedPackages, CompiledPkgInfo, get_compiled_pkg},
        cursor::{ChainInfo, CursorContext},
        runner::SymbolicatorRunner,
    },
    utils::{canonical_path_from_uri, loc_start_to_lsp_position_opt},
};

use lsp_server::{Message, Request, Response};
use lsp_types::{
    CodeAction, CodeActionKind, CodeActionParams, Diagnostic, Position, Range, TextEdit,
    WorkspaceEdit,
};
use move_symbol_pool::Symbol;
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
};
use strum::IntoEnumIterator;
use strum_macros::EnumIter;
use url::Url;
use vfs::VfsPath;

use move_compiler::{
    editions::Flavor,
    expansion::ast::ModuleIdent,
    linters::LintLevel,
    parser::ast::{LeadingNameAccess_, NameAccessChain_},
    shared::{Identifier, Name},
};
use move_package::MoveFlavor;

const REDUNDANT_VECTOR_REST_WILDCARD: &str =
    "The wildcard after '...' is redundant; use bare '...'";

// The following reflects prefixes of error messages for
// problems with a single-element access chain that are
// subject to auto fixes. The constants representing them
// cannot be lifted directly from the Move compiler,
// as they are (at least most of them) dynamically generated
// (in naming/translate.rs).
#[derive(Debug, EnumIter)]
enum SingleElementChainDiagPrefix {
    UnboundType,
    UnboundFunction,
}

impl SingleElementChainDiagPrefix {
    fn as_str(&self) -> &'static str {
        // we include `'` at the end of the prefix as some of the prefixes
        // are shared with error messages that cannot be auto-fixed
        match self {
            SingleElementChainDiagPrefix::UnboundType => "Unbound type '",
            SingleElementChainDiagPrefix::UnboundFunction => "Unbound function '",
        }
    }
}

/// The following reflects prefixes of error messages for
/// problems with a two-element access chain that are subject
/// to auto fixes.
#[derive(Debug, EnumIter)]
enum TwoElementChainDiagPrefix {
    UnresolvedName,
}

impl TwoElementChainDiagPrefix {
    fn as_str(&self) -> &'static str {
        match self {
            TwoElementChainDiagPrefix::UnresolvedName => "Could not resolve the name '",
        }
    }
}

/// Handles inlay hints request of the language server
pub fn on_code_action_request<F: MoveFlavor>(
    context: &Context,
    request: &Request,
    ide_files_root: VfsPath,
    pkg_dependencies: Arc<Mutex<CachedPackages>>,
    move_flavor: Arc<F>,
    flavor: Option<Flavor>,
) {
    let response = Response::new_ok(
        request.id.clone(),
        access_chain_autofix_actions::<F>(
            context,
            request,
            ide_files_root,
            pkg_dependencies,
            move_flavor,
            flavor,
        ),
    );
    eprintln!("code_action_request: {:?}", request);
    if let Err(err) = context.connection.sender.send(Message::Response(response)) {
        eprintln!("could not send code action response: {:?}", err);
    }
}

/// Computes code actions related to access chain autofixes.
fn access_chain_autofix_actions<F: MoveFlavor>(
    context: &Context,
    request: &Request,
    ide_files_root: VfsPath,
    pkg_dependencies: Arc<Mutex<CachedPackages>>,
    move_flavor: Arc<F>,
    flavor: Option<Flavor>,
) -> Vec<CodeAction> {
    let mut code_actions = vec![];

    let params = serde_json::from_value::<CodeActionParams>(request.params.clone())
        .expect("could not deserialize code action request");

    if let Some(action_kinds) = params.context.only {
        // only serving quick fixes for now
        if !action_kinds.contains(&CodeActionKind::QUICKFIX) {
            return code_actions;
        }
    }

    let file_url = params.text_document.uri.clone();
    for diag in &params.context.diagnostics {
        if let Some(action) = redundant_vector_rest_wildcard_action(&file_url, diag) {
            code_actions.push(action);
        }
    }

    if !params.context.diagnostics.iter().any(|diag| {
        SingleElementChainDiagPrefix::iter().any(|prefix| diag.message.starts_with(prefix.as_str()))
            || TwoElementChainDiagPrefix::iter()
                .any(|prefix| diag.message.starts_with(prefix.as_str()))
    }) {
        return code_actions;
    }

    let file_url = params.text_document.uri.clone();
    let Some(file_path) = canonical_path_from_uri(&file_url) else {
        return code_actions;
    };
    let Some(pkg_path) = SymbolicatorRunner::root_dir(&file_path) else {
        return code_actions;
    };

    let Ok((Some(mut compiled_pkg_info), _)) = get_compiled_pkg::<F>(
        pkg_dependencies.clone(),
        ide_files_root,
        &pkg_path,
        LintLevel::None,
        move_flavor,
        flavor,
        Some(&file_path),
    ) else {
        return code_actions;
    };

    let mut symbol_map = context.symbols.lock().unwrap();
    let Some(symbols) = symbol_map.get_mut(&pkg_path) else {
        return code_actions;
    };

    for diag in params.context.diagnostics.into_iter() {
        let file_url = params.text_document.uri.clone();
        let err_pos = diag.range.start;
        let err_msg = diag.message.clone();
        access_chain_autofix_actions_for_error(
            symbols,
            &mut compiled_pkg_info,
            file_url,
            err_pos,
            err_msg,
            Some(diag.clone()),
            &mut code_actions,
        );
    }

    code_actions
}

/// Public function to also be used in tests.
pub fn access_chain_autofix_actions_for_error(
    symbols: &mut Symbols,
    compiled_pkg_info: &mut CompiledPkgInfo,
    file_url: Url,
    err_pos: Position,
    err_msg: String,
    diag: Option<Diagnostic>,
    code_actions: &mut Vec<CodeAction>,
) {
    if !SingleElementChainDiagPrefix::iter().any(|prefix| err_msg.starts_with(prefix.as_str()))
        && !TwoElementChainDiagPrefix::iter().any(|prefix| err_msg.starts_with(prefix.as_str()))
    {
        return;
    }
    if let Some(autocomplete_info) = compiled_pkg_info.compiler_autocomplete_info.clone() {
        symbols.compiler_autocomplete_info = autocomplete_info;
    }
    // compute cursor and update symbols with it
    let Some(file_path) = canonical_path_from_uri(&file_url) else {
        return;
    };
    compute_cursor(symbols, compiled_pkg_info, &file_path, err_pos);
    let Some(ref cursor) = symbols.cursor_context else {
        return;
    };
    let Some(ChainInfo {
        chain,
        kind: _,
        inside_use,
    }) = cursor.find_access_chain()
    else {
        return;
    };
    if inside_use {
        // no auto-fixes in imports
        return;
    }
    match chain.value {
        NameAccessChain_::Single(path_entry) => {
            SingleElementChainDiagPrefix::iter().for_each(|prefix| match prefix {
                SingleElementChainDiagPrefix::UnboundType => {
                    if err_msg.starts_with(prefix.as_str()) {
                        single_element_access_chain_autofixes(
                            code_actions,
                            symbols,
                            cursor,
                            file_url.clone(),
                            path_entry.name,
                            all_mod_structs_to_import(symbols, cursor)
                                .chain(all_mod_enums_to_import(symbols, cursor)),
                            diag.clone(),
                        );
                    }
                }
                SingleElementChainDiagPrefix::UnboundFunction => {
                    if err_msg.starts_with(prefix.as_str()) {
                        single_element_function_autofixes(
                            code_actions,
                            symbols,
                            cursor,
                            file_url.clone(),
                            path_entry.name,
                            all_mod_functions_to_import(symbols, cursor),
                            diag.clone(),
                        );
                    }
                }
            });
        }
        NameAccessChain_::Path(name_path) => {
            if let LeadingNameAccess_::Name(unbound_name) = name_path.root.name.value
                && name_path.entries.len() == 1
            {
                // we assume that diagnostic reporting unbound chain component
                // is on the first element of the chain
                if unbound_name.loc.contains(&cursor.loc) {
                    TwoElementChainDiagPrefix::iter().for_each(|prefix| match prefix {
                        TwoElementChainDiagPrefix::UnresolvedName => {
                            if err_msg.starts_with(prefix.as_str()) {
                                two_element_access_chain_autofixes(
                                    code_actions,
                                    symbols,
                                    cursor,
                                    file_url.clone(),
                                    unbound_name,
                                    name_path.entries[0].name,
                                    all_mod_structs_to_import(symbols, cursor)
                                        .chain(all_mod_enums_to_import(symbols, cursor))
                                        .chain(all_mod_functions_to_import(symbols, cursor)),
                                    diag.clone(),
                                );
                            }
                        }
                    });
                }
            }
        }
    }
}

/// Create auto-fixes for a single unbound element in an access chain.
fn single_element_access_chain_autofixes<I, K>(
    code_actions: &mut Vec<CodeAction>,
    symbols: &Symbols,
    cursor: &CursorContext,
    file_url: Url,
    unbound_name: Name,
    mod_members: I,
    diag: Option<Diagnostic>,
) where
    I: Iterator<Item = (ModuleIdent, K)>,
    K: Iterator<Item = Symbol>,
{
    let Some(unbound_name_lsp_pos) =
        loc_start_to_lsp_position_opt(&symbols.files, &unbound_name.loc)
    else {
        return;
    };
    let mut added_modules = BTreeSet::new();
    for (mod_ident, mod_members) in mod_members {
        // add pkg::module if module name matches unbound name
        if mod_ident.value.module.value() == unbound_name.value
            && !added_modules.contains(&mod_ident)
        {
            added_modules.insert(mod_ident);
            let autofix_prefix = format!("{}::", addr_to_ide_string(&mod_ident.value.address));
            let text_edit = TextEdit {
                range: Range {
                    start: unbound_name_lsp_pos,
                    end: unbound_name_lsp_pos,
                },
                new_text: autofix_prefix.clone(),
            };
            let title = format!("Qualify as `{}{}`", autofix_prefix, unbound_name);
            code_actions.push(access_chain_code_action(
                title,
                vec![text_edit],
                diag.clone(),
                file_url.clone(),
            ));
            // No conflict check is needed for this module import: the unbound-name error
            // fires only when nothing in the leading-name namespace has this name, and a
            // module import only affects that namespace.
            if let Some(import_insertion_info) = import_insertion_info(symbols, cursor) {
                let title = format!("Import as `{}{}`", autofix_prefix, unbound_name);
                let import_text = format!("use {}{}", autofix_prefix, unbound_name);
                let text_edit = auto_import_text_edit(import_text, import_insertion_info);
                code_actions.push(access_chain_code_action(
                    title,
                    vec![text_edit],
                    diag.clone(),
                    file_url.clone(),
                ));
            }
        }
        // add pkg::module::member if member name matches unbound name
        for member_name in mod_members {
            if member_name == unbound_name.value {
                let autofix_prefix = format!(
                    "{}::{}::",
                    addr_to_ide_string(&mod_ident.value.address),
                    mod_ident.value.module
                );
                let text_edit = TextEdit {
                    range: Range {
                        start: unbound_name_lsp_pos,
                        end: unbound_name_lsp_pos,
                    },
                    new_text: autofix_prefix.clone(),
                };
                let title = format!("Qualify as `{}{}`", autofix_prefix, unbound_name);
                code_actions.push(access_chain_code_action(
                    title,
                    vec![text_edit],
                    diag.clone(),
                    file_url.clone(),
                ));
                if let Some(import_insertion_info) = import_insertion_info(symbols, cursor) {
                    let title = format!("Import as `{}{}`", autofix_prefix, unbound_name);
                    let import_text = format!("use {}{}", autofix_prefix, unbound_name);
                    let text_edit = auto_import_text_edit(import_text, import_insertion_info);
                    code_actions.push(access_chain_code_action(
                        title,
                        vec![text_edit],
                        diag.clone(),
                        file_url.clone(),
                    ));
                }
            }
        }
    }
}

/// Create auto-fixes for a single unbound function using module-qualified call style.
/// For `f()`, when the target is `foo::f`, the code action should end up with `foo::f()`
/// and auto-inserted `use pkg::foo;`.
fn single_element_function_autofixes<I, K>(
    code_actions: &mut Vec<CodeAction>,
    symbols: &Symbols,
    cursor: &CursorContext,
    file_url: Url,
    unbound_name: Name,
    mod_functions: I,
    diag: Option<Diagnostic>,
) where
    I: Iterator<Item = (ModuleIdent, K)>,
    K: Iterator<Item = Symbol>,
{
    let Some(unbound_name_lsp_pos) =
        loc_start_to_lsp_position_opt(&symbols.files, &unbound_name.loc)
    else {
        return;
    };
    let info_opt = symbols
        .compiler_autocomplete_info
        .get_path_autocomplete_info(&unbound_name.loc);
    for (mod_ident, mod_functions) in mod_functions {
        for function_name in mod_functions {
            if function_name != unbound_name.value {
                continue;
            }

            // Always offer full qualification; it is valid even when a module import would clash.
            let qualified_prefix = format!(
                "{}::{}::",
                addr_to_ide_string(&mod_ident.value.address),
                mod_ident.value.module
            );
            let text_edit = TextEdit {
                range: Range {
                    start: unbound_name_lsp_pos,
                    end: unbound_name_lsp_pos,
                },
                new_text: qualified_prefix.clone(),
            };
            let title = format!("Qualify as `{}{}`", qualified_prefix, unbound_name);
            code_actions.push(access_chain_code_action(
                title,
                vec![text_edit],
                diag.clone(),
                file_url.clone(),
            ));

            // Then offer the Move-style fix: import the module and qualify the call through it.
            // Without alias info recorded at this location we cannot tell whether the module
            // is already imported (possibly under a different name), and inserting an import
            // blindly could create a duplicate or conflicting `use`, so offer nothing more.
            let Some(info) = info_opt else {
                continue;
            };
            // `module_import_info` returns `None` if the module name is already bound to a
            // different module, a member alias, a named address, or a type parameter, in
            // which case the full-qualification fix above is the only one.
            let Some(import_info) = module_import_info(mod_ident, info) else {
                continue;
            };
            let prefix_edit = TextEdit {
                range: Range {
                    start: unbound_name_lsp_pos,
                    end: unbound_name_lsp_pos,
                },
                new_text: format!("{}::", import_info.module_prefix),
            };
            match import_info.import_text {
                Some(import_text) => {
                    // The module is not in scope yet, so apply both edits as one code action.
                    let Some(import_insertion_info) = import_insertion_info(symbols, cursor) else {
                        continue;
                    };
                    let import_edit =
                        auto_import_text_edit(import_text.clone(), import_insertion_info);
                    let title = format!(
                        "Import `{}` and use `{}::{}`",
                        import_text.trim_start_matches("use "),
                        import_info.module_prefix,
                        unbound_name
                    );
                    code_actions.push(access_chain_code_action(
                        title,
                        vec![prefix_edit, import_edit],
                        diag.clone(),
                        file_url.clone(),
                    ));
                }
                None => {
                    // The module is already in scope, possibly under an alias; only qualify the call.
                    let title = format!(
                        "Qualify as `{}::{}`",
                        import_info.module_prefix, unbound_name
                    );
                    code_actions.push(access_chain_code_action(
                        title,
                        vec![prefix_edit],
                        diag.clone(),
                        file_url.clone(),
                    ));
                }
            }
        }
    }
}

/// Create auto-fixes for a two-element access chain where
/// the first element is unbound.
fn two_element_access_chain_autofixes<I, K>(
    code_actions: &mut Vec<CodeAction>,
    symbols: &Symbols,
    cursor: &CursorContext,
    file_url: Url,
    unbound_first_name: Name,
    second_name: Name,
    mod_members: I,
    diag: Option<Diagnostic>,
) where
    I: Iterator<Item = (ModuleIdent, K)>,
    K: Iterator<Item = Symbol>,
{
    let Some(unbound_name_lsp_pos) =
        loc_start_to_lsp_position_opt(&symbols.files, &unbound_first_name.loc)
    else {
        return;
    };
    for (mod_ident, mod_members) in mod_members {
        for member_name in mod_members {
            if mod_ident.value.module.value() == unbound_first_name.value
                && member_name == second_name.value
            {
                // Fully qualifying the package prefix preserves the existing module-qualified use
                // site, e.g. `foo::Bar` becomes `Pkg::foo::Bar`.
                let qualified_prefix =
                    format!("{}::", addr_to_ide_string(&mod_ident.value.address));
                let text_edit = TextEdit {
                    range: Range {
                        start: unbound_name_lsp_pos,
                        end: unbound_name_lsp_pos,
                    },
                    new_text: qualified_prefix.clone(),
                };
                let title = format!(
                    "Qualify as `{}{}::{}`",
                    qualified_prefix, unbound_first_name, second_name
                );
                code_actions.push(access_chain_code_action(
                    title,
                    vec![text_edit],
                    diag.clone(),
                    file_url.clone(),
                ));
                // Importing the module is enough to resolve the first element of the chain while
                // keeping the source expression as `module::member`.
                let Some(import_insertion_info) = import_insertion_info(symbols, cursor) else {
                    continue;
                };
                let import_text = format!(
                    "use {}::{}",
                    addr_to_ide_string(&mod_ident.value.address),
                    mod_ident.value.module,
                );
                let text_edit = auto_import_text_edit(import_text.clone(), import_insertion_info);
                let title = format!(
                    "Import `{}` for `{}::{}`",
                    import_text.trim_start_matches("use "),
                    unbound_first_name,
                    second_name
                );
                code_actions.push(access_chain_code_action(
                    title,
                    vec![text_edit],
                    diag.clone(),
                    file_url.clone(),
                ));
            }
        }
    }
}

fn redundant_vector_rest_wildcard_action(file_url: &Url, diag: &Diagnostic) -> Option<CodeAction> {
    diag.message
        .starts_with(REDUNDANT_VECTOR_REST_WILDCARD)
        .then(|| {
            access_chain_code_action(
                "Remove redundant vector rest wildcard".to_owned(),
                vec![TextEdit {
                    range: diag.range,
                    new_text: String::new(),
                }],
                Some(diag.clone()),
                file_url.clone(),
            )
        })
}

/// Create code action for fixing access chain.
fn access_chain_code_action(
    title: String,
    text_edits: Vec<TextEdit>,
    diag: Option<Diagnostic>,
    file_url: Url,
) -> CodeAction {
    let mut changes = HashMap::new();
    changes.insert(file_url.clone(), text_edits);
    CodeAction {
        title,
        kind: Some(CodeActionKind::QUICKFIX),
        diagnostics: diag.map(|d| vec![d]),
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        }),
        command: None,
        is_preferred: None,
        disabled: None,
        data: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_redundant_vector_rest_wildcard() {
        let file_url = Url::parse("file:///vector.move").unwrap();
        let range = Range::new(Position::new(3, 12), Position::new(3, 13));
        let diag = Diagnostic::new_simple(range, REDUNDANT_VECTOR_REST_WILDCARD.to_owned());
        let action = redundant_vector_rest_wildcard_action(&file_url, &diag).unwrap();

        assert_eq!(action.title, "Remove redundant vector rest wildcard");
        let edits = action.edit.unwrap().changes.unwrap();
        assert_eq!(edits[&file_url], vec![TextEdit::new(range, String::new())]);
    }
}
