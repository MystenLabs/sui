// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::{collections::BTreeMap, ops::Range, path::PathBuf, str::FromStr};

use anyhow::ensure;
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_spanned::Spanned;

use move_compiler::{
    diagnostics::{
        config::{DiagnosticFilterConfig, DiagnosticFilterSettings, KnownDiagnosticFilters},
        filter::{FilterKind, FilterPrefix, validate_filter_names},
    },
    editions::Edition,
    shared::known_attributes::DiagnosticAttribute,
};

use crate::compatibility::legacy::LegacyData;

use super::{
    EnvironmentName, LocalDepInfo, OnChainAddress, OnChainPlaceholder, PackageName,
    PublishAddresses, ResolverName,
};

/// The on-chain identifier for an environment (such as a chain ID); these are bound to environment
/// names in the `[environments]` table of the manifest
pub type EnvironmentID = String;

/// The name of a mode
pub type ModeName = String;

/// The identifier for a system dependency (in `{system = "dep_id"}` dependencies
pub type SystemDepName = String;

pub type ConfigFilters = BTreeMap<String, LintLevel>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidDiagnosticFilter {
    pub span: Range<usize>,
    pub message: String,
}

struct ValidationError {
    section: String,
    name: String,
    message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticProfile {
    Build,
    Test,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct DiagnosticFilterEntries {
    #[serde(flatten, deserialize_with = "deserialize_diagnostic_levels")]
    filters: ConfigFilters,

    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    build: ConfigFilters,

    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    test: ConfigFilters,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiagnosticConfig {
    pub warning_filters: DiagnosticFilterEntries,
    pub lint_filters: DiagnosticFilterEntries,
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LintLevel {
    Allow,
    Warn,
    Deny,
}

fn deserialize_diagnostic_levels<'de, D>(deserializer: D) -> Result<ConfigFilters, D::Error>
where
    D: Deserializer<'de>,
{
    BTreeMap::<String, toml::Value>::deserialize(deserializer)?
        .into_iter()
        .map(|(name, value)| {
            if value.is_table() {
                return Err(de::Error::custom(format!(
                    "unknown diagnostic profile '{name}', expected 'build' or 'test'"
                )));
            }
            let level = LintLevel::deserialize(value).map_err(de::Error::custom)?;
            Ok((name, level))
        })
        .collect()
}

impl DiagnosticFilterEntries {
    /// Yields each diagnostic name once, with the selected profile overriding the base.
    fn effective_diagnostics(
        &self,
        profile: DiagnosticProfile,
    ) -> impl Iterator<Item = (&String, &LintLevel)> {
        let overrides = match profile {
            DiagnosticProfile::Build => &self.build,
            DiagnosticProfile::Test => &self.test,
        };
        overrides.iter().chain(
            self.filters
                .iter()
                .filter(move |(name, _)| !overrides.contains_key(*name)),
        )
    }

    fn validation_errors(
        &self,
        prefix: FilterPrefix,
        known: &KnownDiagnosticFilters,
    ) -> Vec<ValidationError> {
        let section = if prefix.is_none() {
            "warnings"
        } else {
            "lints"
        };
        let lint_prefix = Some(DiagnosticAttribute::LINT_SYMBOL);
        let mut errors = vec![];
        for (suffix, filters) in [
            ("", &self.filters),
            (".build", &self.build),
            (".test", &self.test),
        ] {
            let configured = filters.keys().map(|name| (prefix, name.as_str()));
            let unknown = match validate_filter_names(configured, known.iter()) {
                Ok(()) => continue,
                Err(unknown) => unknown,
            };
            assert!(
                !unknown.is_empty(),
                "failed filter validation must report an unknown name"
            );
            for (_, name) in unknown {
                let message = if prefix.is_none() {
                    if validate_filter_names([(lint_prefix, name)], known.iter()).is_ok() {
                        format!("lint filter; use [lints{suffix}]")
                    } else {
                        "unknown compiler warning filter".to_owned()
                    }
                } else if validate_filter_names([(None, name)], known.iter()).is_ok() {
                    format!("compiler warning filter; use [warnings{suffix}]")
                } else {
                    "unknown lint filter".to_owned()
                };
                errors.push(ValidationError {
                    section: format!("{section}{suffix}"),
                    name: name.to_owned(),
                    message: format!("  [{section}{suffix}] {name:?}: {message}"),
                });
            }
        }
        errors
    }
}

impl DiagnosticConfig {
    fn validation_errors(&self, known: &KnownDiagnosticFilters) -> Vec<ValidationError> {
        let mut errors = self.warning_filters.validation_errors(None, known);
        errors.extend(
            self.lint_filters
                .validation_errors(Some(DiagnosticAttribute::LINT_SYMBOL), known),
        );
        errors
    }

    /// Returns invalid filter names with byte ranges in the parsed `source` manifest.
    pub fn invalid_filters(
        &self,
        source: &str,
        known: &KnownDiagnosticFilters,
    ) -> anyhow::Result<Vec<InvalidDiagnosticFilter>> {
        let document = toml_edit::ImDocument::parse(source)?;
        self.validation_errors(known)
            .into_iter()
            .map(|error| {
                let table = error.section.split('.').try_fold(
                    document.as_table() as &dyn toml_edit::TableLike,
                    |table, part| table.get(part)?.as_table_like(),
                );
                let span = table
                    .and_then(|table| table.get_key_value(&error.name))
                    .and_then(|(key, _)| key.span())
                    .ok_or_else(|| {
                        anyhow::anyhow!("missing span for [{}] {}", error.section, error.name)
                    })?;
                Ok(InvalidDiagnosticFilter {
                    span,
                    message: error.message,
                })
            })
            .collect()
    }

    /// Resolves the selected profile and rejects invalid diagnostic names in any profile.
    pub fn resolve_for_profile(
        &self,
        profile: DiagnosticProfile,
        known: &KnownDiagnosticFilters,
    ) -> anyhow::Result<DiagnosticFilterSettings> {
        let errors = self.validation_errors(known);
        ensure!(
            errors.is_empty(),
            "invalid diagnostic filter names in Move.toml:\n{}",
            errors
                .iter()
                .map(|error| error.message.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        );
        let config_for_profile = |entries: &DiagnosticFilterEntries| {
            let config = entries
                .effective_diagnostics(profile)
                .map(|(name, level)| (name.as_str().into(), level.filter_kind()))
                .collect::<DiagnosticFilterConfig>();
            (!config.is_empty()).then_some(config)
        };
        Ok(DiagnosticFilterSettings {
            warnings: config_for_profile(&self.warning_filters),
            lints: config_for_profile(&self.lint_filters),
        })
    }
}

impl LintLevel {
    fn filter_kind(self) -> FilterKind {
        match self {
            Self::Allow => FilterKind::Allow,
            Self::Warn => FilterKind::Warn,
            Self::Deny => FilterKind::Deny,
        }
    }
}

// Note: [Manifest] objects should not be mutated or serialized; they are user-defined files so
// tools that write them should use [toml_edit] to set / preserve the formatting. However, we do
// implement [Serialize] and provide [render_as_toml], primarily for generating tests
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ParsedManifest {
    pub package: PackageMetadata,

    #[serde(default)]
    pub warnings: DiagnosticFilterEntries,

    #[serde(default)]
    pub lints: DiagnosticFilterEntries,

    #[serde(default)]
    pub environments: BTreeMap<Spanned<EnvironmentName>, Spanned<EnvironmentID>>,

    #[serde(default)]
    pub dependencies: BTreeMap<Spanned<PackageName>, DefaultDependency>,

    /// Replace dependencies for the given environment.
    #[serde(default)]
    pub dep_replacements:
        BTreeMap<EnvironmentName, BTreeMap<PackageName, Spanned<ReplacementDependency>>>,

    /// Additional information that we may need when we handle legacy packages. This data is only
    /// populated by the legacy parser
    #[serde(skip)]
    pub legacy_data: Option<LegacyData>,
}

/// The `[package]` section of a manifest
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct PackageMetadata {
    pub name: Spanned<PackageName>,

    #[serde(default, deserialize_with = "from_str_option")]
    pub edition: Option<Edition>,

    #[serde(default = "return_true")]
    pub implicit_dependencies: bool,

    #[serde(flatten)]
    pub unrecognized_fields: BTreeMap<String, toml::Value>,
}

fn return_true() -> bool {
    true
}

/// An entry in the `[dependencies]` section of a manifest
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct DefaultDependency {
    #[serde(flatten)]
    pub dependency_info: ManifestDependencyInfo,

    #[serde(rename = "override", default)]
    pub is_override: bool,

    #[serde(default)]
    pub rename_from: Option<PackageName>,

    #[serde(default)]
    pub modes: Option<Vec<ModeName>>,
}

/// An entry in the `[dep-replacements]` section of a manifest
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(bound = "")]
#[serde(rename_all = "kebab-case")]
pub struct ReplacementDependency {
    #[serde(flatten, default)]
    pub dependency: Option<DefaultDependency>,

    #[serde(flatten, default)]
    pub addresses: Option<PublishAddresses>,

    #[serde(default)]
    pub use_environment: Option<EnvironmentName>,
}

/// [ManifestDependencyInfo]s contain the dependency-type-specific things that users write in their
/// Move.toml files in the `dependencies` section.
///
/// There are additional general fields in the manifest format (like `override` or `rename-from`);
/// these are in the [ManifestDependency] or [ManifestDependencyReplacement] types.
#[derive(Debug, Clone, Serialize)]
pub enum ManifestDependencyInfo {
    Git(ManifestGitDependency),
    External(ExternalDependency),
    Local(LocalDepInfo),
    OnChainPlaceholder(OnChainPlaceholder),
    OnChain(OnChainAddress),
    System(SystemDependency),
}

/// An external dependency has the form `{ r.<res> = <data> }`. External
/// dependencies are resolved by external resolvers.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(try_from = "RField", into = "RField")]
pub struct ExternalDependency {
    /// The `<res>` in `{ r.<res> = <data> }`
    pub resolver: ResolverName,

    /// the `<data>` in `{ r.<res> = <data> }`
    pub data: toml::Value,
}

/// A `{git = "..."}` dependency in a manifest
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ManifestGitDependency {
    /// The repository containing the dependency
    #[serde(rename = "git")]
    pub repo: String,

    /// The git commit or branch for the dependency.
    #[serde(default)]
    pub rev: Option<String>,

    /// The subdir within the repository
    #[serde(default)]
    pub subdir: PathBuf,
}

/// A `{system = "..."}` dependency in a manifest
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SystemDependency {
    pub system: SystemDepName,
}

/// Convenience type for serializing/deserializing external deps
#[derive(Serialize, Deserialize)]
struct RField {
    r: BTreeMap<ResolverName, toml::Value>,
}

impl ReplacementDependency {
    /// Convenience method for creating a `{ system = <name>, override = true }` dep
    pub fn override_system_dep(name: &str) -> ReplacementDependency {
        ReplacementDependency {
            dependency: Some(DefaultDependency {
                dependency_info: ManifestDependencyInfo::System(SystemDependency {
                    system: name.into(),
                }),
                is_override: true,
                rename_from: None,
                modes: None,
            }),
            addresses: None,
            use_environment: None,
        }
    }
}

impl<'de> Deserialize<'de> for ManifestDependencyInfo {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // TODO: maybe write a macro to generate this and other similar things
        let data = toml::value::Value::deserialize(deserializer)?;

        if let Some(tbl) = data.as_table() {
            if tbl.contains_key("git") {
                let dep = ManifestGitDependency::deserialize(data).map_err(de::Error::custom)?;
                Ok(ManifestDependencyInfo::Git(dep))
            } else if tbl.contains_key("system") {
                let dep = SystemDependency::deserialize(data).map_err(de::Error::custom)?;
                Ok(ManifestDependencyInfo::System(dep))
            } else if tbl.contains_key("r") {
                let dep = ExternalDependency::deserialize(data).map_err(de::Error::custom)?;
                Ok(ManifestDependencyInfo::External(dep))
            } else if tbl.contains_key("local") {
                let dep = LocalDepInfo::deserialize(data).map_err(de::Error::custom)?;
                Ok(ManifestDependencyInfo::Local(dep))
            } else if tbl.contains_key("on-chain") {
                match &tbl["on-chain"] {
                    toml::Value::Boolean(_) => OnChainPlaceholder::deserialize(data)
                        .map(ManifestDependencyInfo::OnChainPlaceholder)
                        .map_err(de::Error::custom),
                    toml::Value::String(_) => OnChainAddress::deserialize(data)
                        .map(ManifestDependencyInfo::OnChain)
                        .map_err(de::Error::custom),
                    _ => Err(de::Error::custom(
                        "on-chain must be `true` (in [dependencies]) or a hex address string \
                         like \"0x...\" (in [dep-replacements])",
                    )),
                }
            } else {
                Err(de::Error::custom(
                    "Invalid dependency; dependencies must have exactly one of the following fields: `system`, `git`, `r.<resolver>`, `local`, or `on-chain`.",
                ))
            }
        } else {
            Err(de::Error::custom("Dependency must be a table"))
        }
    }
}

impl TryFrom<RField> for ExternalDependency {
    type Error = anyhow::Error;

    /// Convert from [RField] (`{r.<res> = <data>}`) to [ExternalDependency] (`{ res, data }`)
    fn try_from(value: RField) -> Result<Self, Self::Error> {
        ensure!(
            value.r.len() == 1,
            "Externally resolved dependencies may only have one `r.<resolver>` field"
        );

        let (resolver, data) = value
            .r
            .into_iter()
            .next()
            .expect("iterator of length 1 structure is nonempty");

        Ok(Self { resolver, data })
    }
}

impl From<ExternalDependency> for RField {
    fn from(value: ExternalDependency) -> Self {
        Self {
            r: BTreeMap::from([(value.resolver, value.data)]),
        }
    }
}

fn from_str_option<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: FromStr,
    T::Err: std::fmt::Display,
    D: Deserializer<'de>,
{
    let s: Option<String> = Option::deserialize(deserializer)?;
    match s {
        Some(s) => T::from_str(&s).map(Some).map_err(serde::de::Error::custom),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;

    use super::{
        DefaultDependency, DiagnosticConfig, DiagnosticFilterEntries, DiagnosticProfile,
        ExternalDependency, ManifestDependencyInfo, ManifestGitDependency, ParsedManifest,
        ReplacementDependency,
    };
    use FilterKind::{Allow, Deny, Warn};
    use move_compiler::{
        diagnostics::{
            config::{DiagnosticFilterSettings, known_diagnostic_filters},
            filter::{FilterKind, FilterName},
        },
        editions::{Edition, Flavor},
    };
    use std::{collections::BTreeMap, str::FromStr};

    impl ParsedManifest {
        /// (unsafe) convenience method for pulling out a dependency having given `name`
        fn get_dep(&self, name: impl AsRef<str>) -> &DefaultDependency {
            self.dependencies
                .iter()
                .find(|(dep_name, _)| dep_name.as_ref().as_str() == name.as_ref())
                .unwrap()
                .1
        }

        /// (unsafe) convenience method for pulling out a dep-replacement for `env` having given `name`
        fn get_replacement(
            &self,
            env: impl AsRef<str>,
            name: impl AsRef<str>,
        ) -> &ReplacementDependency {
            self.dep_replacements
                .get(env.as_ref())
                .expect("environment exists")
                .iter()
                .find(|(dep_name, _)| dep_name.as_ref().as_str() == name.as_ref())
                .unwrap()
                .1
                .as_ref()
        }
    }

    /// (unsafe) convenience methods for casting to particular dependency types
    impl ManifestDependencyInfo {
        fn as_external(&self) -> &ExternalDependency {
            let Self::External(ext) = self else {
                panic!("expected external dependency")
            };
            ext
        }

        fn as_git(&self) -> &ManifestGitDependency {
            let Self::Git(git) = self else {
                panic!("expected git dependency")
            };
            git
        }
    }

    impl ReplacementDependency {
        /// (unsafe) convenience method for unwrapping the dependency info
        fn info(&self) -> &ManifestDependencyInfo {
            &self.dependency.as_ref().unwrap().dependency_info
        }
    }

    // Smoke tests ///////////////////////////////////////////////////////////////////////

    fn diagnostic_settings(
        source: &str,
        profile: DiagnosticProfile,
        flavor: Flavor,
    ) -> anyhow::Result<DiagnosticFilterSettings> {
        let manifest: ParsedManifest =
            toml_edit::de::from_str(&format!("[package]\nname = 'example'\n{source}"))?;
        let legacy: BTreeMap<String, DiagnosticFilterEntries> = toml::from_str(source)?;
        for (section, entries) in [("warnings", &manifest.warnings), ("lints", &manifest.lints)] {
            assert_eq!(*entries, legacy.get(section).cloned().unwrap_or_default());
            let serialized = toml::to_string(entries)?;
            assert_eq!(
                *entries,
                toml::from_str::<DiagnosticFilterEntries>(&serialized)?
            );
            assert_eq!(
                *entries,
                toml_edit::de::from_str::<DiagnosticFilterEntries>(&serialized)?
            );
        }
        DiagnosticConfig {
            warning_filters: manifest.warnings,
            lint_filters: manifest.lints,
        }
        .resolve_for_profile(profile, &known_diagnostic_filters(flavor))
    }

    fn check_diagnostics(
        source: &str,
        profile: DiagnosticProfile,
        warnings: &[(&str, FilterKind)],
        lints: &[(&str, FilterKind)],
    ) {
        let config = |entries: &[(&str, FilterKind)]| {
            (!entries.is_empty()).then(|| {
                entries
                    .iter()
                    .map(|(name, kind)| (FilterName::from(*name), *kind))
                    .collect()
            })
        };
        assert_eq!(
            diagnostic_settings(source, profile, Flavor::Core).unwrap(),
            DiagnosticFilterSettings {
                warnings: config(warnings),
                lints: config(lints)
            }
        );
    }

    #[test]
    fn base_diagnostics_and_empty_profiles() {
        let source = "[warnings]\nunused = 'deny'\n[lints]\nabort_without_constant = 'allow'";
        for profile in [DiagnosticProfile::Build, DiagnosticProfile::Test] {
            check_diagnostics(
                source,
                profile,
                &[("unused", Deny)],
                &[("abort_without_constant", Allow)],
            );
            check_diagnostics("", profile, &[], &[]);
            check_diagnostics("[lints]\nall = 'warn'", profile, &[], &[("all", Warn)]);
        }
    }

    #[test]
    fn profile_filters_override_base_filters() {
        let source = r#"
            [warnings]
            unused_variable = "allow"
            build = { unused_variable = "deny" }

            [lints]
            all = "deny"
            constant_naming = "warn"
            abort_without_constant = "warn"
            build = { all = "allow", abort_without_constant = "allow" }

            [lints.test]
            abort_without_constant = "deny"
            unneeded_return = "warn"
        "#;
        check_diagnostics(
            source,
            DiagnosticProfile::Build,
            &[("unused_variable", Deny)],
            &[
                ("all", Allow),
                ("constant_naming", Warn),
                ("abort_without_constant", Allow),
            ],
        );
        check_diagnostics(
            source,
            DiagnosticProfile::Test,
            &[("unused_variable", Allow)],
            &[
                ("all", Deny),
                ("constant_naming", Warn),
                ("abort_without_constant", Deny),
                ("unneeded_return", Warn),
            ],
        );
    }

    #[test]
    fn profile_levels_replace_all_base_levels() {
        let levels = [("allow", Allow), ("warn", Warn), ("deny", Deny)];
        for (base, _) in levels {
            for (build, build_kind) in levels {
                for (test, test_kind) in levels {
                    let source = format!(
                        "[lints]\nall = '{base}'\n[lints.build]\nall = '{build}'\n[lints.test]\nall = '{test}'"
                    );
                    check_diagnostics(
                        &source,
                        DiagnosticProfile::Build,
                        &[],
                        &[("all", build_kind)],
                    );
                    check_diagnostics(&source, DiagnosticProfile::Test, &[], &[("all", test_kind)]);
                }
            }
        }
    }

    #[test]
    fn diagnostic_validation_uses_the_effective_flavor() {
        let source = "[lints.test]\npublic_entry = 'deny'";
        for profile in [DiagnosticProfile::Build, DiagnosticProfile::Test] {
            assert!(diagnostic_settings(source, profile, Flavor::Sui).is_ok());
            assert_eq!(
                diagnostic_settings(source, profile, Flavor::Core)
                    .unwrap_err()
                    .to_string(),
                "invalid diagnostic filter names in Move.toml:\n  [lints.test] \"public_entry\": unknown lint filter"
            );
        }
    }

    #[test]
    fn invalid_filter_spans_cover_the_manifest_keys() {
        let source = "# café\n[package]\nname = 'example'\n[warnings]\nabort_without_constant = 'warn'\n\"bad\\n\\\"warning\" = 'warn'\n[lints]\nbuild = { unused_variable = 'deny' }\n[lints.test]\nnot_a_lint = 'allow'";
        let manifest: ParsedManifest = toml_edit::de::from_str(source).unwrap();
        let config = DiagnosticConfig {
            warning_filters: manifest.warnings,
            lint_filters: manifest.lints,
        };
        let errors = config
            .invalid_filters(source, &known_diagnostic_filters(Flavor::Core))
            .unwrap();
        assert_eq!(errors.len(), 4);
        for (error, expected) in errors.iter().zip([
            "abort_without_constant",
            "\"bad\\n\\\"warning\"",
            "unused_variable",
            "not_a_lint",
        ]) {
            assert_eq!(&source[error.span.clone()], expected);
        }
    }

    #[test]
    fn unknown_diagnostic_profiles_are_rejected() {
        let expected = "unknown diagnostic profile 'spec', expected 'build' or 'test'";
        for section in ["warnings", "lints"] {
            for source in [
                format!("[{section}]\nspec = {{ all = 'deny' }}"),
                format!("[{section}.spec]\nall = 'deny'"),
            ] {
                let error = diagnostic_settings(&source, DiagnosticProfile::Build, Flavor::Core)
                    .unwrap_err();
                assert!(error.to_string().contains(expected), "{error}");
                let error = toml::from_str::<BTreeMap<String, DiagnosticFilterEntries>>(&source)
                    .unwrap_err();
                assert!(error.to_string().contains(expected), "{error}");
            }
        }
    }

    #[test]
    fn diagnostic_validation_errors_are_consistent() {
        for suffix in ["", ".build", ".test"] {
            for (section, name, message) in [
                (
                    "warnings",
                    "abort_without_constant",
                    format!("lint filter; use [lints{suffix}]"),
                ),
                (
                    "lints",
                    "unused_variable",
                    format!("compiler warning filter; use [warnings{suffix}]"),
                ),
                (
                    "warnings",
                    "not_a_warning",
                    "unknown compiler warning filter".to_owned(),
                ),
                ("lints", "not_a_lint", "unknown lint filter".to_owned()),
            ] {
                let source = format!("[{section}{suffix}]\n{name} = 'warn'");
                let expected = format!(
                    "invalid diagnostic filter names in Move.toml:\n  [{section}{suffix}] {name:?}: {message}"
                );
                for profile in [DiagnosticProfile::Build, DiagnosticProfile::Test] {
                    assert_eq!(
                        diagnostic_settings(&source, profile, Flavor::Core)
                            .unwrap_err()
                            .to_string(),
                        expected
                    );
                }
            }
        }
    }

    /// Parsing a basic file using a number of features succeeds
    #[test]
    fn basic() {
        let _: ParsedManifest = toml_edit::de::from_str(
            r#"
            [package]
            name = "example"
            edition = "2024"
            license = "Apache-2.0"
            authors = ["Move Team"]
            flavor = "vanilla"

            [environments]
            mainnet = "35834a8a"
            testnet = "4c78adac"

            [dependencies]
            foo = { git = "https://example.com/foo.git", rev = "releases/v1", rename-from = "Foo", override = true}
            qwer = { r.mvr = "@pkg/qwer" }
            tester = { local = "../tester", modes = ["test"] }
            system = { system = "foo" }

            [dep-replacements]
            # used to replace dependencies for specific environments
            mainnet.foo = { git = "https://example.com/foo.git", original-id = "0x6ba0cc1a418ff3bebce0ff9ec3961e6cc794af9bc3a4114fb138d00a4c9274bb", published-at = "0x6ba0cc1a418ff3bebce0ff9ec3961e6cc794af9bc3a4114fb138d00a4c9274bb", use-environment = "mainnet_alpha" }

            [dep-replacements.mainnet.bar]
            git = "https://example.com/bar.git"
            original-id = "0x10775b77a3deea86dd3b4a1dbebd18736f85677535e86db56cdb40c52778da5b"
            published-at = "0x10775b77a3deea86dd3b4a1dbebd18736f85677535e86db56cdb40c52778da5b"
            use-environment = "mainnet_beta"
            "#,
        )
        .unwrap();
    }

    // External resolver formatting //////////////////////////////////////////////////////

    /// Parsing with an external resolver works as expected
    #[test]
    fn parse_basic_external_resolver() {
        let manifest: ParsedManifest = toml_edit::de::from_str(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            mock = { r.mock-resolver = { resolved = { local = "."} } }
            "#,
        )
        .unwrap();

        let dep = manifest.get_dep("mock").dependency_info.as_external();

        assert_eq!(dep.resolver.to_string(), "mock-resolver");
        assert_eq!(
            dep.data,
            toml_edit::de::from_str(r#"resolved = { local = "." }"#).unwrap()
        );
    }

    /// You can only have one external resolver
    #[test]
    fn parse_multiple_external_resolvers() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            foo = { r.mvr = "a", r.ext = "b" }
            "#,
        )
        .unwrap_err()
        .to_string();
        assert_snapshot!(error, @r###"
        TOML parse error at line 7, column 19
          |
        7 |             foo = { r.mvr = "a", r.ext = "b" }
          |                   ^^^^^^^^^^^^^^^^^^^^^^^^^^^^
        Externally resolved dependencies may only have one `r.<resolver>` field
        "###);
    }

    /// external resolver names can't contain invalid characters (DVX-2019)
    #[test]
    fn parse_malformed_external_resolver() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"

            [dependencies]
            foo = { r."foo//bar" = "foo" }
            "#,
        )
        .unwrap_err()
        .to_string();
        assert_snapshot!(error, @r###"
        TOML parse error at line 6, column 19
          |
        6 |             foo = { r."foo//bar" = "foo" }
          |                   ^^^^^^^^^^^^^^^^^^^^^^^^
        invalid character in external resolver name `foo//bar` for key `r`
        "###);
    }

    /// `r` fields (for external deps) must be objects
    #[test]
    fn parse_nonobject_external() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            foo = { r = 0 }
            "#,
        )
        .unwrap_err()
        .to_string();
        assert_snapshot!(error, @r###"
        TOML parse error at line 7, column 19
          |
        7 |             foo = { r = 0 }
          |                   ^^^^^^^^^
        invalid type: integer `0`, expected a map for key `r`
        "###);
    }

    // Implicit dependency parsing ///////////////////////////////////////////////////////

    /// The default value for `implicit-dependencies` is `Enabled`
    #[test]
    fn parse_implicit_deps() {
        let manifest: ParsedManifest = toml_edit::de::from_str(
            r#"
            [package]
            name = "test"
            edition = "2024"
            "#,
        )
        .unwrap();

        assert!(manifest.package.implicit_dependencies);
    }

    /// You can turn implicit deps off
    #[test]
    fn parse_explicit_deps() {
        let manifest: ParsedManifest = toml_edit::de::from_str(
            r#"
            [package]
            name = "test"
            edition = "2024"
            implicit-dependencies = false
            "#,
        )
        .unwrap();

        assert!(!manifest.package.implicit_dependencies);
    }

    /// You need the `git` field to have a git dependency
    #[test]
    fn parse_incomplete_dep() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            foo = { rename-from = "Foo", override = true, rev = "releases/v1" }
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @r###"
        TOML parse error at line 7, column 19
          |
        7 |             foo = { rename-from = "Foo", override = true, rev = "releases/v1" }
          |                   ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
        Invalid dependency; dependencies must have exactly one of the following fields: `system`, `git`, `r.<resolver>`, `local`, or `on-chain`.
        "###);
    }

    #[test]
    fn parse_empty_dep() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            foo = {}
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @r###"
        TOML parse error at line 7, column 19
          |
        7 |             foo = {}
          |                   ^^
        Invalid dependency; dependencies must have exactly one of the following fields: `system`, `git`, `r.<resolver>`, `local`, or `on-chain`.
        "###);
    }

    /// You can override the complete dependency location information (e.g. a new `git` field) in a
    /// `dep-replacement`
    #[test]
    fn parse_git_override() {
        let manifest: ParsedManifest = toml_edit::de::from_str(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            foo = { git = "foo-default.git", rev = "1234" }

            [dep-replacements]
            # Note: the combined dep here should have no revision; the entire dep is overridden
            mainnet.foo = { git = "foo-replacement.git" }
            "#,
        )
        .unwrap();

        let dep = manifest.get_dep("foo").dependency_info.as_git();
        let replacement = manifest.get_replacement("mainnet", "foo").info().as_git();

        assert_eq!(dep.repo, "foo-default.git");
        assert_eq!(dep.rev, Some("1234".into()));

        assert_eq!(replacement.repo, "foo-replacement.git");
        assert_eq!(replacement.rev, None);
    }

    /// If overriding the address of a dependency, you can't just provide the published-at
    #[test]
    #[ignore] // TODO: this test is currently failing because the extra stuff just gets dropped
    fn parse_published_at_without_original_id() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dep-replacements]
            mainnet.foo = { published-at = "1234" }
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @"TODO");
    }

    /// If overriding the address of a dependency, you can't just provide the original-id
    #[test]
    #[ignore] // TODO: this test is currently failing because the extra stuff just gets dropped
    fn parse_original_id_without_published_at() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dep-replacements]
            mainnet.foo = { original-id = "1234" }
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @"TODO");
    }

    // Basic TOML error messages /////////////////////////////////////////////////////////

    /// Top level fields can't be repeated
    #[test]
    fn parse_duplicate_top_level_field() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "name"
            edition = "2024"

            [package]
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @r###"
        TOML parse error at line 6, column 13
          |
        6 |             [package]
          |             ^
        invalid table header
        duplicate key `package` in document root
        "###);
    }

    /// No unrecognized fields at top level
    #[test]
    fn test_unknown_toplevel_field() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "name"
            edition = "2024"

            [unknown]
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @r"
        TOML parse error at line 6, column 14
          |
        6 |             [unknown]
          |              ^^^^^^^
        unknown field `unknown`, expected one of `package`, `warnings`, `lints`, `environments`, `dependencies`, `dep-replacements`
        ");
    }

    // `package` section parsing /////////////////////////////////////////////////////////

    /// Check that we're parsing the [package] section correctly
    #[test]
    fn test_all_package_fields() {
        let manifest: ParsedManifest = toml_edit::de::from_str(
            r#"
            [package]
            # non-ignored fields
            name = "name"
            edition = "2024"

            # ignored fields
            flavor = "core"
            license = "license"
            authors = ["some author"]
            other_fields = "fine"

            [environments]
            mainnet = "35834a8a"
            "#,
        )
        .unwrap();

        assert_eq!(manifest.package.name.as_ref().as_str(), "name");
        assert_eq!(
            manifest.package.edition,
            Some(Edition::from_str("2024").unwrap())
        );

        let unrecognized = manifest.package.unrecognized_fields.keys();
        assert_eq!(
            unrecognized.collect::<Vec<_>>(),
            ["authors", "flavor", "license", "other_fields"]
        );
    }

    /// Unrecognized fields should produce warnings
    #[test]
    #[ignore] // TODO: we need a way to collect warnings in unit tests
    fn parse_unrecognized_package_fields() {
        // TODO: we're not actually producing these warnings!
        todo!()
    }

    /// [package] must be present
    #[test]
    fn parse_no_package_section() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [dependencies]
            "#,
        )
        .unwrap_err()
        .to_string();
        assert_snapshot!(error, @r###"
        TOML parse error at line 1, column 1
          |
        1 | 
          | ^
        missing field `package`
        "###);
    }

    /// package.name must be present
    #[test]
    fn parse_no_package_name() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            edition = "2024"
            "#,
        )
        .unwrap_err()
        .to_string();
        assert_snapshot!(error, @r###"
        TOML parse error at line 2, column 13
          |
        2 |             [package]
          |             ^^^^^^^^^
        missing field `name`
        "###);
    }

    /// package.name must be a string
    #[test]
    fn parse_integer_package_name() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = 1
            edition = "2024"
            "#,
        )
        .unwrap_err()
        .to_string();
        assert_snapshot!(error, @r###"
        TOML parse error at line 3, column 20
          |
        3 |             name = 1
          |                    ^
        invalid type: integer `1`, expected a string
        "###);
    }

    /// package.name must be nonempty
    #[test]
    fn parse_empty_package_name() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = ""
            edition = "2024"
            "#,
        )
        .unwrap_err()
        .to_string();
        assert_snapshot!(error, @r###"
        TOML parse error at line 3, column 20
          |
        3 |             name = ""
          |                    ^^
        Invalid identifier ''
        "###);
    }

    /// package.name must be an identifier
    #[test]
    fn parse_nonident_package_name() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "®´∑œ"
            edition = "2024"
            "#,
        )
        .unwrap_err()
        .to_string();
        assert_snapshot!(error, @r###"
        TOML parse error at line 3, column 20
          |
        3 |             name = "®´∑œ"
          |                    ^^^^^^^^^^^
        Invalid identifier '®´∑œ'
        "###);
    }

    /// package.edition not allowed
    #[test]
    fn parse_unsupported_edition() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2025"
            "#,
        )
        .unwrap_err()
        .to_string();
        assert_snapshot!(error, @r###"
        TOML parse error at line 4, column 23
          |
        4 |             edition = "2025"
          |                       ^^^^^^
        Unsupported edition "2025". Current supported editions include: "legacy", "2024.alpha", "2024.beta", and "2024"
        "###);
    }

    /// package edition must be recognized
    #[test]
    #[ignore] // TODO: this validation currently doesn't happen during parsing. Should it?
    fn parse_unknown_edition() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "unknown"
            "#,
        )
        .unwrap_err()
        .to_string();
        assert_snapshot!(error, @"");
    }

    /// Environment IDs must be strings
    #[test]
    fn test_invalid_env_id() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "name"
            edition = "2024"

            [environments]
            mainnet = 1234
            "#,
        )
        .unwrap_err()
        .to_string();
        assert_snapshot!(error, @r###"
        TOML parse error at line 7, column 23
          |
        7 |             mainnet = 1234
          |                       ^^^^
        invalid type: integer `1234`, expected a string
        "###);
    }

    /// Rename-from must be a string
    #[test]
    fn test_invalid_rename_from() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "name"
            edition = "2024"

            [dependencies]
            a = { local = "a", rename-from = { "A" = "B" } }
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @r###"
        TOML parse error at line 7, column 46
          |
        7 |             a = { local = "a", rename-from = { "A" = "B" } }
          |                                              ^^^^^^^^^^^^^
        invalid type: map, expected a string
        "###);
    }

    /// Rename-from must be a valid identifier
    #[test]
    fn test_nonident_rename_from() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "name"
            edition = "2024"

            [dependencies]
            a = { local = "a", rename-from = "0xff" }
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @r###"
        TOML parse error at line 7, column 46
          |
        7 |             a = { local = "a", rename-from = "0xff" }
          |                                              ^^^^^^
        Invalid identifier '0xff'
        "###);
    }

    // Tests to remove? //////////////////////////////////////////////////////////////////

    /// Authors must be an array
    #[test]
    #[ignore] // TODO: do we want to validate `authors` type? we currently don't
    fn test_authors() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "name"
            edition = "2024"
            authors = [1]
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @"TODO");

        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "name"
            edition = "2024"
            authors = "me@mystenlabs.com"
            "#,
        )
        .unwrap_err()
        .to_string();
        assert_snapshot!(error, @"TODO");
    }

    /// You can't add partial dependency information (e.g. just updating the `rev` field) in a
    /// `dep-replacement`
    #[test]
    #[ignore] // TODO: pkg-alt this test is currently failing because the extra stuff just gets dropped
    fn parse_git_partial_replacement() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dep-replacements]
            mainnet.foo = { rev = "foo-replacement.git" }
        "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @"TODO");
    }

    // Unsorted tests ////////////////////////////////////////////////////////////////////

    /// `local` field must be a path
    #[test]
    fn parse_local_integer_path() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            a = { local = 1 }
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @r###"
        TOML parse error at line 7, column 17
          |
        7 |             a = { local = 1 }
          |                 ^^^^^^^^^^^^^
        invalid type: integer `1`, expected path string for key `local`
        "###);
    }

    // On-chain dependency parsing ///////////////////////////////////////////////////

    /// Parsing `on-chain = true` in [dependencies] succeeds
    #[test]
    fn parse_on_chain_flag() {
        let manifest: ParsedManifest = toml_edit::de::from_str(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            foo = { on-chain = true }
            "#,
        )
        .unwrap();

        assert!(matches!(
            manifest.get_dep("foo").dependency_info,
            ManifestDependencyInfo::OnChainPlaceholder(_)
        ));
    }

    /// Parsing `on-chain = "0x1234"` in [dep-replacements] succeeds
    #[test]
    fn parse_on_chain_address_in_replacement() {
        let _: ParsedManifest = toml_edit::de::from_str(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            foo = { on-chain = true }

            [dep-replacements]
            mainnet.foo = { on-chain = "0x0000000000000000000000000000000000000000000000000000000000000001" }
            "#,
        )
        .unwrap();
    }

    /// Parsing `on-chain = false` is rejected
    #[test]
    fn parse_on_chain_false() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            foo = { on-chain = false }
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @r###"
        TOML parse error at line 7, column 19
          |
        7 |             foo = { on-chain = false }
          |                   ^^^^^^^^^^^^^^^^^^^^
        Expected the constant `true` for key `on-chain`
        "###);
    }

    /// Parsing `on-chain = 42` is rejected
    #[test]
    fn parse_on_chain_integer() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            foo = { on-chain = 42 }
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @r###"
        TOML parse error at line 7, column 19
          |
        7 |             foo = { on-chain = 42 }
          |                   ^^^^^^^^^^^^^^^^^
        on-chain must be `true` (in [dependencies]) or a hex address string like "0x..." (in [dep-replacements])
        "###);
    }

    /// Parsing a short hex address like `on-chain = "0x1"` succeeds (addresses are zero-padded)
    #[test]
    fn parse_on_chain_short_address() {
        let _: ParsedManifest = toml_edit::de::from_str(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            foo = { on-chain = true }

            [dep-replacements]
            mainnet.foo = { on-chain = "0x1" }
            "#,
        )
        .unwrap();
    }

    /// Parsing an address longer than 32 bytes should be a parse error.
    // TODO(DVX-2143): currently silently drops the invalid address due to serde flatten+default
    #[test]
    #[ignore]
    fn parse_on_chain_too_long_address() {
        toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            foo = { on-chain = true }

            [dep-replacements]
            mainnet.foo = { on-chain = "0x00000000000000000000000000000000000000000000000000000000000000000001" }
            "#,
        )
        .unwrap_err();
    }

    /// Parsing an invalid hex string should be a parse error.
    // TODO(DVX-2143): currently silently drops the invalid address due to serde flatten+default
    #[test]
    #[ignore]
    fn parse_on_chain_invalid_hex() {
        toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [dependencies]
            foo = { on-chain = true }

            [dep-replacements]
            mainnet.foo = { on-chain = "0x0000q" }
            "#,
        )
        .unwrap_err();
    }

    /// [addresses] is dead ♥
    #[test]
    fn parse_addresses_section() {
        let error = toml_edit::de::from_str::<ParsedManifest>(
            r#"
            [package]
            name = "test"
            edition = "2024"

            [addresses]
            legacy = 0x0
            "#,
        )
        .unwrap_err()
        .to_string();

        assert_snapshot!(error, @r"
        TOML parse error at line 6, column 14
          |
        6 |             [addresses]
          |              ^^^^^^^^^
        unknown field `addresses`, expected one of `package`, `warnings`, `lints`, `environments`, `dependencies`, `dep-replacements`
        ");
    }
}
