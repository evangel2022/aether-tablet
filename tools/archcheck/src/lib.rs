//! Standalone AST checker for Rust Core architecture boundaries.
//!
//! This crate is intentionally outside `crates/` and is not a Core runtime
//! dependency. It parses Rust source with `syn` and reports paths/imports that
//! cross the process/filesystem/network/platform boundary.
//!
//! Known limits:
//! - Macro-expanded code and proc-macro output are not fully analyzed. The
//!   unexpanded macro token stream is scanned fail-closed for forbidden names.
//! - External build-script command behavior and third-party crate internals
//!   are outside scope.
//! - The checker is a source-level guard, not a proof of system security.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use syn::parse::Parser;
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{
    Attribute, Expr, ExprLit, Item, ItemUse, Lit, Macro, Meta, Path as SynPath, Token, UseTree,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub message: String,
}

impl Violation {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

const FORBIDDEN_PATH_SEGMENTS: &[&str] = &[
    "tauri",
    "windows",
    "windows_sys",
    "winapi",
    "web_sys",
    "wasm_bindgen",
    "react",
];

/// Exact, auditable test-only A0 source allowlist. Path names are not proof of
/// test-only reachability; `a0_root_guarded` must also validate the module root.
const A0_TEST_FILES: &[&str] = &[
    "crates/aether-core/src/core_loop/a0/command.rs",
    "crates/aether-core/src/core_loop/a0/dispatcher.rs",
    "crates/aether-core/src/core_loop/a0/executor.rs",
    "crates/aether-core/src/core_loop/a0/identity.rs",
    "crates/aether-core/src/core_loop/a0/mod.rs",
    "crates/aether-core/src/core_loop/a0/test_support.rs",
    "crates/aether-core/src/core_loop/a0/tests.rs",
];

pub fn analyze_source(
    source: &str,
    allow_exit_code: bool,
    allow_fs: bool,
) -> Result<Vec<Violation>, syn::Error> {
    analyze_source_with_options(source, allow_exit_code, allow_fs, false)
}

/// Layered I/O authority for one source file.
///
/// The Core crates (`aether-domain`, `aether-protocol`, `aether-platform-api`,
/// `aether-core`) keep the strict, original posture: no filesystem, network,
/// process or Windows-conditional code at all.
///
/// The two boundary crates own I/O by construction and are therefore granted
/// the *capability* they exist for, and nothing more:
///
/// - `aether-platform-windows` implements the platform adapter: it may use the
///   filesystem and Windows-conditional code (`cfg(windows)`), because that is
///   precisely its single responsibility. It may not use the network.
/// - `aether-host` is the composition root and the loopback HTTP adapter: it
///   may use the filesystem, the network and the process API (exit codes and
///   child commands) plus Windows-conditional code.
///
/// Role grants never relax the rules that apply to every crate: the
/// platform/UI path denylist (`tauri`, `windows`, `windows_sys`, `winapi`,
/// `web_sys`, `wasm_bindgen`, `react`), the TestPrincipal/`a0` test-identity
/// rule and the public Core Loop/Persistence exposure rule all remain in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoRole {
    /// Core crates: no I/O of any kind (original, unchanged posture).
    Core,
    /// `aether-platform-windows`: filesystem + Windows-conditional code.
    PlatformAdapter,
    /// `aether-host`: composition root with filesystem, network and process.
    CompositionRoot,
    /// P1-3A-4 `aether-llm`: the network and nothing else.
    ///
    /// Added because an LLM gateway is unavoidably a network client, while the
    /// Core crates it feeds must stay network-free. Reusing `CompositionRoot`
    /// would have handed a model client the filesystem and the process API as
    /// well, which it has no use for -- so this role grants *less* than the
    /// existing wide one, not more.
    ///
    /// Network only: no filesystem, no process API, no Windows-conditional code,
    /// and none of the platform/UI path segments beyond what every role may use.
    NetworkClient,
}

impl IoRole {
    fn allows_fs(self) -> bool {
        matches!(self, Self::PlatformAdapter | Self::CompositionRoot)
    }

    fn allows_net(self) -> bool {
        matches!(self, Self::CompositionRoot | Self::NetworkClient)
    }

    fn allows_process(self) -> bool {
        matches!(self, Self::CompositionRoot)
    }

    /// Process access inside a *test-only* file of the platform adapter.
    ///
    /// The adapter's integration tests must spawn real child processes to prove
    /// OS-level lock exclusion; that is the only way to demonstrate the
    /// property. The grant is scoped by the caller to `tests/*.rs` files, and
    /// the adapter's production sources never receive it.
    fn allows_test_process(self, in_tests_dir: bool) -> bool {
        matches!(self, Self::PlatformAdapter) && in_tests_dir
    }

    fn allows_windows_cfg(self) -> bool {
        // P1-3A-4: `NetworkClient` must NOT qualify. The previous `!Core` spelling
        // would have granted Windows-conditional code to any newly added role by
        // default, which is the wrong direction for a least-privilege grant. The
        // grant is now spelled out per role.
        matches!(self, Self::PlatformAdapter | Self::CompositionRoot)
    }

    /// Whether this role may name the `windows` path segment.
    ///
    /// `windows` is on the platform/UI denylist because Core crates must not
    /// reach for platform implementation details. The Windows platform adapter
    /// exists to do exactly that, so for that role the segment is permitted.
    /// `tauri`, `windows_sys`, `winapi`, `web_sys`, `wasm_bindgen` and `react`
    /// stay forbidden for every role.
    fn allows_windows_segment(self) -> bool {
        matches!(self, Self::PlatformAdapter)
    }
}

fn analyze_source_with_options(
    source: &str,
    allow_exit_code: bool,
    allow_fs: bool,
    allow_test_identity: bool,
) -> Result<Vec<Violation>, syn::Error> {
    analyze_source_with_role(source, allow_exit_code, allow_fs, allow_test_identity, IoRole::Core)
}

/// Whether a source path lives directly under a crate `tests/` directory.
fn path_is_in_tests_dir(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == "tests")
}

fn analyze_source_with_role(
    source: &str,
    allow_exit_code: bool,
    allow_fs: bool,
    allow_test_identity: bool,
    role: IoRole,
) -> Result<Vec<Violation>, syn::Error> {
    let file = syn::parse_file(source)?;
    let mut visitor = BoundaryVisitor {
        allow_exit_code,
        allow_fs,
        allow_test_identity,
        role,
        in_tests_dir: false,
        source_relative: None,
        source_dir: None,
        module_dir: None,
        repo_root: None,
        inclusions: Vec::new(),
        violations: Vec::new(),
    };
    visitor.visit_file(&file);
    Ok(visitor.violations)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ModuleResolution {
    Root,
    PathLoaded,
    OrdinaryModule,
    IncludedText,
}

#[derive(Debug, Clone)]
struct SourceInclusion {
    path: PathBuf,
    module_dir: Option<PathBuf>,
    resolution: ModuleResolution,
}

#[derive(Clone, Copy)]
enum InclusionMode {
    Path,
    Ordinary,
    Include,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AnalysisContext {
    path: PathBuf,
    module_dir: PathBuf,
    resolution: ModuleResolution,
    allow_fs: bool,
    allow_test_identity: bool,
}

pub fn analyze_file(
    path: &Path,
    allow_exit_code: bool,
    allow_fs: bool,
) -> Result<Vec<Violation>, String> {
    analyze_file_with_role(path, allow_exit_code, allow_fs, IoRole::Core)
}

/// Analyze one file under an explicit [`IoRole`].
///
/// The role is derived by the caller from the crate the file belongs to; it
/// only widens the I/O capabilities that crate owns by design.
pub fn analyze_file_with_role(
    path: &Path,
    allow_exit_code: bool,
    allow_fs: bool,
    role: IoRole,
) -> Result<Vec<Violation>, String> {
    let canonical_path = std::fs::canonicalize(path)
        .map_err(|error| format!("failed to resolve {}: {error}", path.display()))?;
    let Some(repo_root) = find_repo_root(&canonical_path) else {
        return Err(format!(
            "failed to find a verifiable repository root for {}",
            canonical_path.display()
        ));
    };
    let root_relative = relative_repo_path(&canonical_path, &repo_root);
    let root_context = AnalysisContext {
        path: canonical_path.clone(),
        module_dir: normalize_module_dir(&module_dir_for_source(&canonical_path)),
        resolution: ModuleResolution::Root,
        allow_fs: allow_fs || root_relative.as_deref().is_some_and(is_explicit_fs_path),
        allow_test_identity: is_a0_allowlisted(&canonical_path, &repo_root),
    };
    let mut completed = HashSet::new();
    let mut active = HashSet::new();
    let mut violations = Vec::new();
    analyze_context(
        &repo_root,
        &root_context,
        "",
        allow_exit_code,
        role,
        &mut completed,
        &mut active,
        &mut violations,
    )?;
    Ok(violations)
}

fn analyze_context(
    repo_root: &Path,
    context: &AnalysisContext,
    origin: &str,
    allow_exit_code: bool,
    role: IoRole,
    completed: &mut HashSet<AnalysisContext>,
    active: &mut HashSet<AnalysisContext>,
    violations: &mut Vec<Violation>,
) -> Result<(), String> {
    if completed.contains(context) {
        return Ok(());
    }
    if !active.insert(context.clone()) {
        // Active recursion on the same analysis context is a cycle. A different
        // module-directory context is a distinct identity and is analyzed.
        return Ok(());
    }
    let analysis = (|| -> Result<(), String> {
        let source = std::fs::read_to_string(&context.path)
            .map_err(|error| format!("failed to read {}: {error}", context.path.display()))?;
        let file = syn::parse_file(&source)
            .map_err(|error| format!("failed to parse {}: {error}", context.path.display()))?;
        let source_relative = relative_repo_path(&context.path, repo_root);
        let origin_label = if origin.is_empty() {
            context.path.display().to_string()
        } else {
            format!("{origin} -> {}", context.path.display())
        };
        let mut visitor = BoundaryVisitor {
            allow_exit_code,
            allow_fs: context.allow_fs,
            allow_test_identity: context.allow_test_identity,
            role,
            in_tests_dir: path_is_in_tests_dir(&context.path),
            source_relative,
            source_dir: context.path.parent().map(Path::to_path_buf),
            module_dir: Some(context.module_dir.clone()),
            repo_root: Some(repo_root.to_path_buf()),
            inclusions: Vec::new(),
            violations: Vec::new(),
        };
        visitor.visit_file(&file);
        for mut violation in visitor.violations {
            violation.message = format!("{origin_label}: {}", violation.message);
            violations.push(violation);
        }
        for inclusion in visitor.inclusions {
            let target_relative = relative_repo_path(&inclusion.path, repo_root);
            let target_allow_test = is_a0_allowlisted(&inclusion.path, repo_root);
            let target_module_dir = normalize_module_dir(
                &inclusion
                    .module_dir
                    .unwrap_or_else(|| context.module_dir.clone()),
            );
            let target_context = AnalysisContext {
                path: inclusion.path,
                module_dir: target_module_dir,
                resolution: inclusion.resolution,
                allow_fs: context.allow_fs
                    || target_relative.as_deref().is_some_and(is_explicit_fs_path),
                allow_test_identity: target_allow_test,
            };
            analyze_context(
                repo_root,
                &target_context,
                &origin_label,
                allow_exit_code,
                role,
                completed,
                active,
                violations,
            )?;
        }
        Ok(())
    })();
    active.remove(context);
    if analysis.is_ok() {
        completed.insert(context.clone());
    }
    analysis
}

fn normalize_module_dir(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
            Component::RootDir | Component::Prefix(_) => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn is_explicit_fs_path(relative: &str) -> bool {
    matches!(
        relative,
        "crates/aether-core/src/core_loop/persistence/store_marker_tests.rs"
            | "crates/aether-core/src/bin/export-schema.rs"
    )
}

fn module_dir_for_source(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    if matches!(stem, "mod" | "lib" | "main") {
        parent.to_path_buf()
    } else {
        parent.join(stem)
    }
}

fn module_dir_for_path_module(path: &Path) -> PathBuf {
    path.parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

fn find_repo_root(path: &Path) -> Option<PathBuf> {
    let mut current = path.parent();
    while let Some(directory) = current {
        if directory.join(".git").exists() || directory.join("crates").is_dir() {
            return std::fs::canonicalize(directory).ok();
        }
        current = directory.parent();
    }
    None
}

fn relative_repo_path(path: &Path, repo_root: &Path) -> Option<String> {
    let relative = path.strip_prefix(repo_root).ok()?;
    Some(
        relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/")
            .to_ascii_lowercase(),
    )
}

fn attribute_is_exact_cfg_test(attribute: &Attribute) -> bool {
    if !attribute.path().is_ident("cfg") {
        return false;
    }
    let Ok(meta) = attribute.parse_args::<Meta>() else {
        return false;
    };
    matches!(meta, Meta::Path(path) if path.is_ident("test"))
}

fn attributes_are_exact_cfg_test(attributes: &[Attribute]) -> bool {
    let cfg_attributes = attributes
        .iter()
        .filter(|attribute| {
            attribute.path().is_ident("cfg") || attribute.path().is_ident("cfg_attr")
        })
        .collect::<Vec<_>>();
    cfg_attributes.len() == 1 && attribute_is_exact_cfg_test(cfg_attributes[0])
}

fn a0_root_guarded(repo_root: &Path) -> bool {
    let root_file = repo_root.join("crates/aether-core/src/core_loop/mod.rs");
    let Ok(source) = std::fs::read_to_string(root_file) else {
        return false;
    };
    let Ok(file) = syn::parse_file(&source) else {
        return false;
    };
    let mut declarations = 0_u32;
    let mut guarded = false;
    for item in file.items {
        if let Item::Mod(module) = item {
            if module.ident == "a0" {
                declarations += 1;
                guarded = attributes_are_exact_cfg_test(&module.attrs)
                    && matches!(module.vis, syn::Visibility::Inherited)
                    && module.content.is_none()
                    && !module
                        .attrs
                        .iter()
                        .any(|attribute| attribute.path().is_ident("path"));
            }
        }
    }
    declarations == 1 && guarded
}

fn is_a0_allowlisted(path: &Path, repo_root: &Path) -> bool {
    let Some(relative) = relative_repo_path(path, repo_root) else {
        return false;
    };
    A0_TEST_FILES.contains(&relative.as_str()) && a0_root_guarded(repo_root)
}

struct BoundaryVisitor {
    allow_exit_code: bool,
    allow_fs: bool,
    allow_test_identity: bool,
    role: IoRole,
    /// True when the analyzed file lives in a crate `tests/` directory.
    in_tests_dir: bool,
    source_relative: Option<String>,
    source_dir: Option<PathBuf>,
    module_dir: Option<PathBuf>,
    repo_root: Option<PathBuf>,
    inclusions: Vec<SourceInclusion>,
    violations: Vec<Violation>,
}

impl BoundaryVisitor {
    fn report_path(&mut self, segments: &[String]) {
        if segments.is_empty() {
            return;
        }

        if !self.allow_test_identity
            && segments
                .iter()
                .any(|segment| segment == "TestPrincipal" || segment == "a0")
        {
            self.violations.push(Violation::new(format!(
                "test-only identity path is forbidden outside core_loop/a0: {}",
                segments.join("::")
            )));
        }

        if segments.iter().any(|segment| segment == "net") && !self.role.allows_net() {
            self.violations.push(Violation::new(format!(
                "network path is forbidden: {}",
                segments.join("::")
            )));
        }

        if segments.iter().any(|segment| segment == "fs") && !self.allow_fs && !self.role.allows_fs()
        {
            self.violations.push(Violation::new(format!(
                "filesystem path is forbidden: {}",
                segments.join("::")
            )));
        }

        if let Some(process_index) = segments.iter().position(|segment| segment == "process") {
            let allowed_process = self.role.allows_process()
                || self.role.allows_test_process(self.in_tests_dir)
                || (self.allow_exit_code
                    && segments
                        .iter()
                        .enumerate()
                        .filter(|(_, segment)| *segment == "process")
                        .all(|(index, _)| {
                            segments.get(index + 1).map(String::as_str) == Some("ExitCode")
                        }));
            if !allowed_process {
                self.violations.push(Violation::new(format!(
                    "process path is forbidden: {}",
                    segments.join("::")
                )));
            }
            let _ = process_index;
        }

        for segment in segments {
            if FORBIDDEN_PATH_SEGMENTS.contains(&segment.as_str()) {
                if segment == "windows" && self.role.allows_windows_segment() {
                    continue;
                }
                self.violations.push(Violation::new(format!(
                    "platform/UI path is forbidden: {}",
                    segments.join("::")
                )));
                break;
            }
        }
    }

    fn check_use_tree(&mut self, tree: &UseTree, prefix: &mut Vec<String>) {
        match tree {
            UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                self.check_use_tree(&path.tree, prefix);
                prefix.pop();
            }
            UseTree::Name(name) => {
                prefix.push(name.ident.to_string());
                self.report_path(prefix);
                prefix.pop();
            }
            UseTree::Rename(rename) => {
                prefix.push(rename.ident.to_string());
                self.report_path(prefix);
                prefix.pop();
            }
            UseTree::Glob(_) => self.report_path(prefix),
            UseTree::Group(group) => {
                for item in &group.items {
                    self.check_use_tree(item, prefix);
                }
            }
        }
    }

    fn check_path_meta(&mut self, meta: &Meta, depth: usize) {
        if depth > 16 {
            self.violations.push(Violation::new(
                "cfg_attr nesting exceeds the supported analysis depth",
            ));
            return;
        }
        match meta {
            Meta::NameValue(name_value) if name_value.path.is_ident("path") => {
                match &name_value.value {
                    Expr::Lit(ExprLit {
                        lit: Lit::Str(literal),
                        ..
                    }) => {
                        self.check_source_inclusion(
                            &literal.value(),
                            "#[path]/cfg_attr path",
                            true,
                            InclusionMode::Path,
                        );
                    }
                    _ => self.violations.push(Violation::new(
                        "#[path] target must be a literal resolvable source path",
                    )),
                }
            }
            Meta::List(list) if list.path.is_ident("cfg_attr") => {
                let nested =
                    Punctuated::<Meta, Token![,]>::parse_terminated.parse2(list.tokens.clone());
                match nested {
                    Ok(items) => {
                        for item in items {
                            self.check_path_meta(&item, depth + 1);
                        }
                    }
                    Err(_) => self.violations.push(Violation::new(
                        "cfg_attr metadata cannot be statically parsed",
                    )),
                }
            }
            Meta::List(list) if list.path.is_ident("path") => {
                self.violations.push(Violation::new(
                    "#[path] must use literal name-value metadata",
                ));
            }
            _ => {}
        }
    }

    fn check_source_inclusion(
        &mut self,
        literal: &str,
        kind: &str,
        source_inclusion: bool,
        mode: InclusionMode,
    ) {
        let Some(source_dir) = &self.source_dir else {
            if source_inclusion {
                self.violations.push(Violation::new(format!(
                    "{kind} source inclusion is unresolvable outside a known source file"
                )));
            }
            return;
        };
        let Some(repo_root) = &self.repo_root else {
            if source_inclusion {
                self.violations.push(Violation::new(format!(
                    "{kind} source inclusion is outside a verifiable repository"
                )));
            }
            return;
        };
        let raw = literal.replace('\\', "/");
        let target = Path::new(&raw);
        if target.is_absolute()
            || target
                .components()
                .any(|part| matches!(part, Component::Prefix(_) | Component::RootDir))
        {
            self.violations.push(Violation::new(format!(
                "{kind} path must be relative: {literal}"
            )));
            return;
        }
        let mut resolved = source_dir.clone();
        for component in target.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    if !resolved.pop() {
                        self.violations.push(Violation::new(format!(
                            "{kind} path escapes its source root: {literal}"
                        )));
                        return;
                    }
                }
                Component::Normal(part) => resolved.push(part),
                Component::RootDir | Component::Prefix(_) => {
                    self.violations.push(Violation::new(format!(
                        "{kind} path is not a stable relative source path: {literal}"
                    )));
                    return;
                }
            }
        }
        if !resolved.starts_with(repo_root) {
            self.violations.push(Violation::new(format!(
                "{kind} path escapes the repository: {literal}"
            )));
            return;
        }
        let Ok(canonical) = std::fs::canonicalize(&resolved) else {
            self.violations.push(Violation::new(format!(
                "{kind} source path is unresolvable: {literal}"
            )));
            return;
        };
        if !canonical.starts_with(repo_root) {
            self.violations.push(Violation::new(format!(
                "{kind} canonical path escapes the repository: {literal}"
            )));
            return;
        }
        self.check_resolved_source(canonical, kind, source_inclusion, mode);
    }

    fn check_resolved_source(
        &mut self,
        canonical: PathBuf,
        kind: &str,
        source_inclusion: bool,
        mode: InclusionMode,
    ) {
        let Some(repo_root) = &self.repo_root else {
            if source_inclusion {
                self.violations.push(Violation::new(format!(
                    "{kind} source inclusion is outside a verifiable repository"
                )));
            }
            return;
        };
        let a0_target = is_a0_allowlisted(&canonical, repo_root);
        let canonical_text = canonical
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        let in_a0_tree =
            canonical_text.contains("/core_loop/a0/") || canonical_text.ends_with("/core_loop/a0");
        if in_a0_tree && !a0_target {
            self.violations.push(Violation::new(format!(
                "{kind} target is outside the exact A0 test-only allowlist: {}",
                canonical.display()
            )));
            return;
        }
        if a0_target && !self.allow_test_identity {
            self.violations.push(Violation::new(format!(
                "{kind} may not load test-only A0 source from production: {}",
                canonical.display()
            )));
            return;
        }
        if source_inclusion {
            if canonical
                .extension()
                .and_then(|extension| extension.to_str())
                != Some("rs")
            {
                self.violations.push(Violation::new(format!(
                    "{kind} source target is not a Rust source file: {}",
                    canonical.display()
                )));
                return;
            }
            if !canonical.is_file() {
                self.violations.push(Violation::new(format!(
                    "{kind} source target is not a regular file: {}",
                    canonical.display()
                )));
                return;
            }
            let (inclusion_module_dir, resolution) = match mode {
                InclusionMode::Path => (
                    Some(module_dir_for_path_module(&canonical)),
                    ModuleResolution::PathLoaded,
                ),
                InclusionMode::Ordinary => (
                    Some(module_dir_for_source(&canonical)),
                    ModuleResolution::OrdinaryModule,
                ),
                InclusionMode::Include => (self.module_dir.clone(), ModuleResolution::IncludedText),
            };
            self.inclusions.push(SourceInclusion {
                path: canonical,
                module_dir: inclusion_module_dir,
                resolution,
            });
        }
    }

    fn has_path_meta(meta: &Meta, depth: usize) -> bool {
        if depth > 16 {
            return true;
        }
        match meta {
            Meta::NameValue(name_value) => name_value.path.is_ident("path"),
            Meta::List(list) if list.path.is_ident("cfg_attr") => {
                let parsed =
                    Punctuated::<Meta, Token![,]>::parse_terminated.parse2(list.tokens.clone());
                parsed
                    .map(|items| {
                        items
                            .iter()
                            .any(|item| Self::has_path_meta(item, depth + 1))
                    })
                    .unwrap_or(true)
            }
            Meta::List(list) => list.path.is_ident("path"),
            Meta::Path(_) => false,
        }
    }

    fn is_a0_root_source(&self) -> bool {
        self.source_relative.as_deref() == Some("crates/aether-core/src/core_loop/mod.rs")
    }

    fn check_ordinary_module(&mut self, node: &syn::ItemMod) {
        if node
            .attrs
            .iter()
            .any(|attribute| Self::has_path_meta(&attribute.meta, 0))
        {
            // The path/cfg_attr checker owns the target resolution.
            return;
        }
        let Some(module_dir) = &self.module_dir else {
            self.violations.push(Violation::new(format!(
                "ordinary module {} has no source directory context",
                node.ident
            )));
            return;
        };
        let name = node.ident.to_string();
        let candidate_file = module_dir.join(format!("{name}.rs"));
        let candidate_mod = module_dir.join(&name).join("mod.rs");
        let file_target = std::fs::canonicalize(&candidate_file).ok();
        let mod_target = std::fs::canonicalize(&candidate_mod).ok();
        let target = match (file_target, mod_target) {
            (Some(target), None) | (None, Some(target)) => target,
            (None, None) => {
                self.violations.push(Violation::new(format!(
                    "ordinary module {} is unresolvable under {}",
                    name,
                    module_dir.display()
                )));
                return;
            }
            (Some(_), Some(_)) => {
                self.violations.push(Violation::new(format!(
                    "ordinary module {} is ambiguous under {}",
                    name,
                    module_dir.display()
                )));
                return;
            }
        };
        if self.is_a0_root_source() && name == "a0" && attributes_are_exact_cfg_test(&node.attrs) {
            let Some(repo_root) = &self.repo_root else {
                self.violations
                    .push(Violation::new("A0 root has no repository context"));
                return;
            };
            if is_a0_allowlisted(&target, repo_root) {
                self.inclusions.push(SourceInclusion {
                    path: target,
                    module_dir: Some(module_dir_for_source(&candidate_mod)),
                    resolution: ModuleResolution::OrdinaryModule,
                });
                return;
            }
        }
        self.check_resolved_source(
            target,
            &format!("ordinary module {name}"),
            true,
            InclusionMode::Ordinary,
        );
    }
}

impl<'ast> Visit<'ast> for BoundaryVisitor {
    fn visit_item_use(&mut self, node: &'ast ItemUse) {
        self.check_use_tree(&node.tree, &mut Vec::new());
    }

    fn visit_path(&mut self, path: &'ast SynPath) {
        let segments = path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect::<Vec<_>>();
        self.report_path(&segments);
        visit::visit_path(self, path);
    }

    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if node.content.is_some() {
            let previous = self.module_dir.clone();
            if let Some(module_dir) = &previous {
                self.module_dir = Some(module_dir.join(node.ident.to_string()));
            }
            visit::visit_item_mod(self, node);
            self.module_dir = previous;
            return;
        }
        self.check_ordinary_module(node);
        visit::visit_item_mod(self, node);
    }

    fn visit_attribute(&mut self, attribute: &'ast Attribute) {
        if attribute.path().is_ident("cfg") || attribute.path().is_ident("cfg_attr") {
            let tokens = attribute.meta.to_token_stream().to_string();
            if (tokens.contains("windows") || tokens.contains("target_os = \"windows\""))
                && !self.role.allows_windows_cfg()
            {
                self.violations
                    .push(Violation::new("Windows cfg attribute is forbidden"));
            }
        }
        self.check_path_meta(&attribute.meta, 0);
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        // Macro expansion is outside syn's typed AST. Inspect the unexpanded
        // token stream fail-closed for forbidden API names; strings/comments
        // are not identifiers and remain ignored.
        self.scan_macro_tokens(&mac.tokens);
        let macro_name = mac
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string());
        match macro_name.as_deref() {
            Some("include") => match syn::parse2::<syn::LitStr>(mac.tokens.clone()) {
                Ok(literal) => {
                    self.check_source_inclusion(
                        &literal.value(),
                        "include!",
                        true,
                        InclusionMode::Include,
                    );
                }
                Err(_) => self.violations.push(Violation::new(
                    "include! source target must be a literal resolvable path",
                )),
            },
            Some("include_str") | Some("include_bytes") => {
                if let Ok(literal) = syn::parse2::<syn::LitStr>(mac.tokens.clone()) {
                    self.check_source_inclusion(
                        &literal.value(),
                        "data include",
                        false,
                        InclusionMode::Include,
                    );
                }
                // Dynamic data-only includes cannot introduce executable Rust
                // source; they are allowed but do not bypass the identity rule.
            }
            _ => {}
        }
        visit::visit_macro(self, mac);
    }
}

impl BoundaryVisitor {
    fn scan_macro_tokens(&mut self, tokens: &TokenStream) {
        for token in tokens.clone() {
            match token {
                TokenTree::Ident(ident) => {
                    let name = ident.to_string();
                    // The role-aware capabilities apply here too: a composition
                    // root or platform adapter may legitimately name these APIs
                    // in a macro expansion.
                    let io_forbidden = (name == "process"
                        && !self.role.allows_process()
                        && !self.role.allows_test_process(self.in_tests_dir))
                        || (name == "fs" && !self.role.allows_fs() && !self.allow_fs)
                        || (name == "net" && !self.role.allows_net());
                    if io_forbidden {
                        self.violations.push(Violation::new(format!(
                            "forbidden API name in macro token stream: {name}"
                        )));
                    } else if FORBIDDEN_PATH_SEGMENTS.contains(&name.as_str()) {
                        self.violations.push(Violation::new(format!(
                            "platform/UI name in macro token stream: {name}"
                        )));
                    } else if !self.allow_test_identity && (name == "TestPrincipal" || name == "a0")
                    {
                        self.violations.push(Violation::new(format!(
                            "test-only identity name in macro token stream: {name}"
                        )));
                    }
                }
                TokenTree::Group(group) => self.scan_macro_tokens(&group.stream()),
                TokenTree::Literal(_) | TokenTree::Punct(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{analyze_source, analyze_source_with_options, AnalysisContext, ModuleResolution};
    use std::path::PathBuf;

    #[test]
    fn analysis_context_identity_includes_module_dir_and_policy() {
        let context = AnalysisContext {
            path: PathBuf::from("/repo/src/shared.rs"),
            module_dir: PathBuf::from("/repo/src/context_a"),
            resolution: ModuleResolution::OrdinaryModule,
            allow_fs: false,
            allow_test_identity: false,
        };
        let different_module_dir = AnalysisContext {
            module_dir: PathBuf::from("/repo/src/context_b"),
            ..context.clone()
        };
        let different_resolution = AnalysisContext {
            resolution: ModuleResolution::PathLoaded,
            ..context.clone()
        };
        let different_fs_policy = AnalysisContext {
            allow_fs: true,
            ..context.clone()
        };
        let different_identity_policy = AnalysisContext {
            allow_test_identity: true,
            ..context.clone()
        };
        assert_ne!(context, different_module_dir);
        assert_ne!(context, different_resolution);
        assert_ne!(context, different_fs_policy);
        assert_ne!(context, different_identity_policy);
    }

    fn violations(source: &str, allow_exit_code: bool, allow_fs: bool) -> Vec<String> {
        analyze_source(source, allow_exit_code, allow_fs)
            .expect("test source must parse")
            .into_iter()
            .map(|violation| violation.message)
            .collect()
    }

    fn rejected(source: &str, needle: &str) {
        let messages = violations(source, true, false);
        assert!(
            messages.iter().any(|message| message.contains(needle)),
            "expected {needle:?}, got {messages:?}"
        );
    }

    #[test]
    fn rejects_direct_process_import() {
        rejected("use std::process::Command;", "process path");
    }

    #[test]
    fn rejects_grouped_process_import() {
        rejected("use std::{process::Command};", "process path");
    }

    #[test]
    fn rejects_nested_grouped_process_import() {
        rejected("use std::{process::{Command, Child}};", "process path");
    }

    #[test]
    fn rejects_std_alias_process() {
        rejected(
            "use std as s; fn f() { let _ = s::process::Command::new(\"x\"); }",
            "process path",
        );
    }

    #[test]
    fn rejects_process_symbol_alias() {
        rejected(
            "use std::process::Command as Cmd; fn f() { let _ = Cmd::new(\"x\"); }",
            "process path",
        );
    }

    #[test]
    fn rejects_fully_qualified_process_path() {
        rejected(
            "fn f() { let _ = std::process::Command::new(\"x\"); }",
            "process path",
        );
    }

    #[test]
    fn rejects_whitespace_process_path() {
        rejected(
            "fn f() { let _ = std :: process :: Command :: new(\"x\"); }",
            "process path",
        );
    }

    #[test]
    fn rejects_grouped_filesystem_import() {
        rejected("use std::{fs};", "filesystem path");
    }

    #[test]
    fn rejects_filesystem_alias_path() {
        rejected(
            "use std as s; fn f() { let _ = s::fs::read(\"x\"); }",
            "filesystem path",
        );
    }

    #[test]
    fn rejects_network_path() {
        rejected(
            "fn f() { let _ = std::net::TcpStream::connect(\"localhost:1234\"); }",
            "network path",
        );
    }

    #[test]
    fn rejects_process_child() {
        rejected(
            "fn f() { let _: Option<std::process::Child> = None; }",
            "process path",
        );
    }

    #[test]
    fn rejects_process_stdio() {
        rejected(
            "fn f() { let _ = std::process::Stdio::null(); }",
            "process path",
        );
    }

    #[test]
    fn allows_exit_code_only_in_core() {
        let messages = violations(
            "use std::process::ExitCode; fn f() -> ExitCode { ExitCode::SUCCESS }",
            true,
            false,
        );
        assert!(messages.is_empty(), "{messages:?}");
        let rejected_messages = violations(
            "use std::process::ExitCode; fn f() -> ExitCode { ExitCode::SUCCESS }",
            false,
            false,
        );
        assert!(!rejected_messages.is_empty(), "non-core must reject");
    }

    #[test]
    fn allows_filesystem_only_in_exporter() {
        let messages = violations("use std::fs; use std::path::Path;", false, true);
        assert!(messages.is_empty(), "{messages:?}");
        let rejected_messages = violations("use std::fs; use std::path::Path;", false, false);
        assert!(!rejected_messages.is_empty());
    }

    #[test]
    fn comments_do_not_trigger_process_detection() {
        let messages = violations(
            "// use std::process::Command;\nfn f() { /* std::process::Command */ }",
            false,
            false,
        );
        assert!(messages.is_empty(), "{messages:?}");
    }

    #[test]
    fn string_literals_do_not_trigger_process_detection() {
        let messages = violations(
            "fn f() { let _ = \"std::process::Command\"; }",
            false,
            false,
        );
        assert!(messages.is_empty(), "{messages:?}");
    }

    #[test]
    fn rejects_forbidden_platform_path() {
        rejected(
            "use windows::Win32::Foundation::HANDLE;",
            "platform/UI path",
        );
    }

    #[test]
    fn rejects_windows_cfg_attribute() {
        rejected("#[cfg(windows)]\nfn f() {}", "Windows cfg attribute");
    }

    #[test]
    fn comments_do_not_trigger_windows_cfg_detection() {
        let messages = violations(
            "// #[cfg(windows)]\nfn f() { /* #[cfg(windows)] */ }",
            false,
            false,
        );
        assert!(messages.is_empty(), "{messages:?}");
    }

    #[test]
    fn rejects_forbidden_api_in_macro_definition() {
        rejected(
            "macro_rules! bad { () => { std::process::Command::new(\"cmd\") }; }\nfn f() { bad!(); }",
            "macro token stream",
        );
    }

    #[test]
    fn strings_inside_macros_do_not_trigger_detection() {
        let messages = violations(
            "fn f() { let _ = format!(\"std::process::Command\"); }",
            false,
            false,
        );
        assert!(messages.is_empty(), "{messages:?}");
    }

    fn identity_violations(source: &str, allow_test_identity: bool) -> Vec<String> {
        analyze_source_with_options(source, false, false, allow_test_identity)
            .expect("identity test source must parse")
            .into_iter()
            .map(|violation| violation.message)
            .collect()
    }

    #[test]
    fn allows_test_identity_only_on_a0_path() {
        let source = "use crate::core_loop::a0::identity::TestPrincipal;\n\
                      fn f() { let _ = TestPrincipal::new(\"x\", \"TEST\"); }";
        assert!(
            identity_violations(source, true).is_empty(),
            "a0 test-only source must be accepted"
        );
        assert!(
            !identity_violations(source, false).is_empty(),
            "production source must be rejected"
        );
    }

    #[test]
    fn rejects_test_identity_direct_and_aliased_imports() {
        for source in [
            "use crate::core_loop::a0::identity::TestPrincipal;",
            "use crate::core_loop::a0::identity::TestPrincipal as TP;",
            "use crate::core_loop::a0 as bridge;",
        ] {
            let messages = identity_violations(source, false);
            assert!(
                messages
                    .iter()
                    .any(|message| message.contains("test-only identity")),
                "import bypass was not rejected: {source} -> {messages:?}"
            );
        }
    }

    #[test]
    fn rejects_test_identity_glob_and_reexports() {
        for source in [
            "use crate::core_loop::a0::identity::*;",
            "pub use crate::core_loop::a0::identity::TestPrincipal as TP;",
            "pub(crate) mod bridge { pub use crate::core_loop::a0 as x; }",
        ] {
            let messages = identity_violations(source, false);
            assert!(
                messages
                    .iter()
                    .any(|message| message.contains("test-only identity")),
                "re-export/glob bypass was not rejected: {source} -> {messages:?}"
            );
        }
    }

    #[test]
    fn rejects_qualified_test_identity_and_macro_tokens() {
        for source in [
            "fn f() { let _ = crate::core_loop::a0::identity::TestPrincipal::new(\"x\", \"TEST\"); }",
            "macro_rules! m { () => { TestPrincipal::new(\"x\", \"TEST\") }; }",
        ] {
            let messages = identity_violations(source, false);
            assert!(
                messages.iter().any(|message| message.contains("test-only identity")),
                "qualified/macro bypass was not rejected: {source} -> {messages:?}"
            );
        }
    }
}
