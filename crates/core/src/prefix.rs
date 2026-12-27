//! A prepared prefix as the engine stores it, and the checks a prefix run's
//! rebinds must pass against the shape declared at prepare time.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use crate::types;
use crate::v8 as sandbox;

/// Validate the globals a `PrefixRun` carries. Only declared bridge stubs may
/// be re-installed; value globals are frozen with the prefix. A name declared
/// as a data or string global is `FrozenBinding`, anything else
/// `UndeclaredBinding`. Mirrors `extractBridgeGlobals` in the TS client.
pub(crate) fn validate_global_rebinds(
    globals: &[types::HostGlobalDef],
    declared_stubs: &[String],
    declared: &[types::HostGlobalDef],
) -> Result<(), sandbox::RunError> {
    for def in globals {
        let (name, is_stub) = match def {
            types::HostGlobalDef::Bridge { name, .. } => (name.as_str(), true),
            types::HostGlobalDef::StringExpr { name, .. }
            | types::HostGlobalDef::Data { name, .. }
            | types::HostGlobalDef::Shim { name, .. } => (name.as_str(), false),
        };
        if is_stub && declared_stubs.iter().any(|d| d == name) {
            continue;
        }
        let frozen = declared.iter().any(|d| {
            matches!(d, types::HostGlobalDef::StringExpr { name: n, .. }
                | types::HostGlobalDef::Data { name: n, .. } if n == name)
        });
        return Err(if frozen {
            sandbox::RunError::FrozenBinding(format!(
                "global '{name}' is a value global, frozen with the prefix — only function globals can be rebound"
            ))
        } else {
            sandbox::RunError::UndeclaredBinding(format!(
                "global '{name}' was not declared at precompile time"
            ))
        });
    }
    Ok(())
}

/// Validate the host-import rebinds a `PrefixRun` requested against the shape
/// declared at `Precompile`. Only declared host-module *function leaves* may
/// be re-pointed at a new host handler. An unknown specifier or path is
/// `UndeclaredBinding`; a source module or data leaf is declared but frozen
/// with the prefix — `FrozenBinding`.
pub(crate) fn validate_import_rebinds(
    rebinds: &[types::ImportRebind],
    declared: &[types::ImportBinding],
) -> Result<(), sandbox::RunError> {
    for rb in rebinds {
        let Some(binding) = declared.iter().find(|b| b.specifier == rb.specifier) else {
            return Err(sandbox::RunError::UndeclaredBinding(format!(
                "import '{}' was not declared at precompile time",
                rb.specifier
            )));
        };
        let exports = match &binding.module {
            types::ImportModule::Source(_) => {
                return Err(sandbox::RunError::FrozenBinding(format!(
                    "import '{}' is a source module — source imports are frozen \
                     with the prefix and cannot be rebound at prefix.call() time",
                    rb.specifier
                )))
            }
            types::ImportModule::Host(exports) => exports,
        };
        match find_host_node(exports, &rb.path) {
            Ok(types::HostModuleNode::Function) => {}
            Ok(types::HostModuleNode::Data(_)) => {
                return Err(sandbox::RunError::FrozenBinding(format!(
                    "import '{}'.{} is a data leaf, not a function — data leaves \
                     cannot be rebound",
                    rb.specifier,
                    rb.path.join(".")
                )))
            }
            Ok(types::HostModuleNode::Object(_)) => {
                return Err(sandbox::RunError::UndeclaredBinding(format!(
                    "import '{}'.{} was not declared at precompile time",
                    rb.specifier,
                    rb.path.join(".")
                )))
            }
            Err(depth) => {
                return Err(sandbox::RunError::UndeclaredBinding(format!(
                    "import '{}'.{} was not declared at precompile time",
                    rb.specifier,
                    rb.path[..depth].join(".")
                )))
            }
        }
    }
    Ok(())
}

/// Follow a path of key segments through a host-module tree. `Err` carries
/// the length of the path up to and including the first segment not found.
fn find_host_node<'a>(
    entries: &'a [(String, types::HostModuleNode)],
    path: &[String],
) -> Result<&'a types::HostModuleNode, usize> {
    let mut entries = entries;
    let mut node = None;
    for (i, segment) in path.iter().enumerate() {
        let found = entries
            .iter()
            .find(|(k, _)| k == segment)
            .map(|(_, n)| n)
            .ok_or(i + 1)?;
        if let types::HostModuleNode::Object(children) = found {
            entries = children;
        } else if i + 1 < path.len() {
            return Err(path.len());
        }
        node = Some(found);
    }
    node.ok_or(path.len())
}

/// Source plus the declared global and import shape of one prepared prefix.
/// Behind an `Arc`, so a run takes a refcount, not a deep copy.
pub struct PrefixData {
    /// The engine's numeric alias for this version, unique per attempt: the
    /// warm registry's key, and named by the fatal OOM line.
    pub id: u64,
    /// The prefix module source, exactly as validated at precompile time.
    pub code: String,
    /// Filename the prefix was declared with (module origin in stacks).
    pub filename: Option<String>,
    /// The code hash sent at prepare; a run must carry the same one.
    pub hash: [u8; 16],
    /// The heap lines set at prepare; every run on the prefix gets them.
    pub heap: types::HeapLimits,
    /// The full precompile-time global defs, replayed into every run's
    /// context before the prefix evaluates (value globals as values, bridge
    /// callables as throwing placeholders).
    pub globals: Vec<types::HostGlobalDef>,
    /// Bridge stub names declared at precompile time, the only globals a
    /// PrefixRun may carry; anything else is ERR_UNDECLARED_BINDING, or
    /// ERR_FROZEN_BINDING for a declared data or string global.
    pub declared_globals: Vec<String>,
    /// Imports declared at precompile time, used as-is by every run; a run's
    /// rebinds may only re-point host function leaves.
    pub declared_imports: Vec<types::ImportBinding>,
    /// V8 code cache for `code`, set once by an untainted instance after a call concludes
    /// with no run live on it.
    /// Only ever read back for these exact bytes: V8 checks a cache's source
    /// by length alone.
    pub code_cache: OnceLock<Box<[u8]>>,
}

/// One version of a prefix: runnable, or broken by a deterministic cold-start
/// failure. A broken entry keeps only its hash, heap lines and the clamped
/// failure; the source is dropped and refusals share the failure by refcount.
pub enum PrefixEntry {
    Ready(Arc<PrefixData>),
    Broken {
        hash: [u8; 16],
        heap: types::HeapLimits,
        cause: Arc<types::RunErrorPayload>,
    },
}

impl PrefixEntry {
    pub fn hash(&self) -> &[u8; 16] {
        match self {
            PrefixEntry::Ready(data) => &data.hash,
            PrefixEntry::Broken { hash, .. } => hash,
        }
    }

    pub fn heap(&self) -> types::HeapLimits {
        match self {
            PrefixEntry::Ready(data) => data.heap,
            PrefixEntry::Broken { heap, .. } => *heap,
        }
    }

    /// The alias while it is runnable; a broken version has no warm state.
    pub fn alias(&self) -> Option<u64> {
        match self {
            PrefixEntry::Ready(data) => Some(data.id),
            PrefixEntry::Broken { .. } => None,
        }
    }
}

/// A version and who holds it; it goes with its last holder.
pub(crate) struct Version {
    pub entry: PrefixEntry,
    pub holders: Vec<types::MemberId>,
}

/// The stored prefixes, by id. Under one id the versions differ in hash or heap
/// lines, and each member holds at most one of them.
#[derive(Default)]
pub(crate) struct PrefixStore {
    ids: HashMap<String, Vec<Version>>,
}

impl PrefixStore {
    /// The version `member` holds under `id`.
    pub fn held(&self, member: types::MemberId, id: &str) -> Option<&Version> {
        self.ids
            .get(id)?
            .iter()
            .find(|v| v.holders.contains(&member))
    }

    /// The version of `id` with this hash and these heap lines, whoever holds it.
    pub fn same(
        &mut self,
        id: &str,
        hash: &[u8; 16],
        heap: types::HeapLimits,
    ) -> Option<&mut Version> {
        self.ids
            .get_mut(id)?
            .iter_mut()
            .find(|v| v.entry.hash() == hash && v.entry.heap() == heap)
    }

    /// The runnable version of `id` with this alias.
    pub fn ready(&mut self, id: &str, alias: u64) -> Option<&mut Version> {
        self.ids
            .get_mut(id)?
            .iter_mut()
            .find(|v| v.entry.alias() == Some(alias))
    }

    /// Add a version; `same` found none, and its holder holds no other of `id`.
    pub fn insert(&mut self, id: String, version: Version) {
        self.ids.entry(id).or_default().push(version);
    }

    /// Drop the hold of `member` on `id`; returns the version if it was the last.
    pub fn give_up(&mut self, member: types::MemberId, id: &str) -> Option<PrefixEntry> {
        let versions = self.ids.get_mut(id)?;
        let pos = versions.iter().position(|v| v.holders.contains(&member))?;
        versions[pos].holders.retain(|m| *m != member);
        if !versions[pos].holders.is_empty() {
            return None;
        }
        let gone = versions.swap_remove(pos).entry;
        if versions.is_empty() {
            self.ids.remove(id);
        }
        Some(gone)
    }

    /// Every id `member` holds.
    pub fn ids_of(&self, member: types::MemberId) -> Vec<String> {
        self.ids
            .iter()
            .filter(|(_, versions)| versions.iter().any(|v| v.holders.contains(&member)))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Drop the versions of `id`, only those with `hash` if given, for all holders.
    pub fn forget(&mut self, id: &str, hash: Option<&[u8; 16]>) -> Vec<PrefixEntry> {
        let Some(versions) = self.ids.get_mut(id) else {
            return Vec::new();
        };
        let (gone, left): (Vec<_>, Vec<_>) = std::mem::take(versions)
            .into_iter()
            .partition(|v| hash.is_none_or(|h| v.entry.hash() == h));
        if left.is_empty() {
            self.ids.remove(id);
        } else {
            *versions = left;
        }
        gone.into_iter().map(|v| v.entry).collect()
    }

    /// Every version with its id, in no order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Version)> {
        self.ids
            .iter()
            .flat_map(|(id, versions)| versions.iter().map(move |v| (id, v)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_rebind_paths_match_whole_key_segments() {
        let declared = vec![types::ImportBinding {
            specifier: "api".into(),
            module: types::ImportModule::Host(vec![(
                "x".into(),
                types::HostModuleNode::Object(vec![
                    ("a.b".into(), types::HostModuleNode::Function),
                    (
                        "c".into(),
                        types::HostModuleNode::Object(vec![(
                            "d".into(),
                            types::HostModuleNode::Function,
                        )]),
                    ),
                ]),
            )]),
        }];
        let check = |path: &[&str]| {
            let rebind = types::ImportRebind {
                specifier: "api".into(),
                path: path.iter().map(|s| s.to_string()).collect(),
            };
            validate_import_rebinds(&[rebind], &declared)
        };

        assert!(check(&["x", "a.b"]).is_ok());
        assert!(check(&["x", "c", "d"]).is_ok());
        assert!(matches!(
            check(&["x", "a", "b"]),
            Err(sandbox::RunError::UndeclaredBinding(m)) if m == "import 'api'.x.a was not declared at precompile time"
        ));
        assert!(matches!(
            check(&["x", "c.d"]),
            Err(sandbox::RunError::UndeclaredBinding(_))
        ));
    }

    #[test]
    fn prefix_run_globals_may_only_rebind_declared_bridge_stubs() {
        let declared = vec![
            types::HostGlobalDef::bridge("tool"),
            types::HostGlobalDef::Data {
                name: "config".into(),
                blob: Vec::new(),
                enumerable: true,
            },
            types::HostGlobalDef::StringExpr {
                name: "expr".into(),
                expr: "1".into(),
                enumerable: true,
            },
            types::HostGlobalDef::Shim {
                name: "shimmed".into(),
                shim: "(h) => h".into(),
                handler_name: "__iso4_shimmed_h".into(),
                enumerable: true,
            },
        ];
        let stubs: Vec<String> = declared
            .iter()
            .filter_map(|g| g.bridge_stub_name().map(str::to_string))
            .collect();
        let check = |globals: Vec<types::HostGlobalDef>| {
            validate_global_rebinds(&globals, &stubs, &declared)
        };

        assert!(check(vec![
            types::HostGlobalDef::bridge("tool"),
            types::HostGlobalDef::bridge("__iso4_shimmed_h")
        ])
        .is_ok());
        assert!(matches!(
            check(vec![types::HostGlobalDef::bridge("other")]),
            Err(sandbox::RunError::UndeclaredBinding(_))
        ));
        assert!(matches!(
            check(vec![types::HostGlobalDef::bridge("console")]),
            Err(sandbox::RunError::UndeclaredBinding(_))
        ));
        assert!(matches!(
            check(vec![types::HostGlobalDef::bridge("config")]),
            Err(sandbox::RunError::FrozenBinding(_))
        ));
        assert!(matches!(
            check(vec![types::HostGlobalDef::bridge("expr")]),
            Err(sandbox::RunError::FrozenBinding(_))
        ));
        assert!(matches!(
            check(vec![types::HostGlobalDef::Data { name: "config".into(), blob: Vec::new(), enumerable: true }]),
            Err(sandbox::RunError::FrozenBinding(m)) if m.contains("frozen with the prefix")
        ));
        assert!(matches!(
            check(vec![types::HostGlobalDef::Data { name: "fresh".into(), blob: Vec::new(), enumerable: true }]),
            Err(sandbox::RunError::UndeclaredBinding(m)) if m == "global 'fresh' was not declared at precompile time"
        ));
        assert!(matches!(
            check(vec![types::HostGlobalDef::StringExpr {
                name: "fresh".into(),
                expr: "1".into(),
                enumerable: true
            }]),
            Err(sandbox::RunError::UndeclaredBinding(_))
        ));
        assert!(matches!(
            check(vec![types::HostGlobalDef::Shim {
                name: "shimmed".into(),
                shim: "(h) => h".into(),
                handler_name: "__iso4_shimmed_h".into(),
                enumerable: true,
            }]),
            Err(sandbox::RunError::UndeclaredBinding(_))
        ));
    }
}
