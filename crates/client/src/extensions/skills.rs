use crate::progress::{PrepareEvent, PrepareStage, TransferKind, TransferProgress};
use crate::{
    ClientError, Result,
    protocol::{Request, SkillFile},
    remote::Remote,
};
use remote_codex_adapter::thread::Codex;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// Maps session Skill paths to verified assets in the selected environment.
#[derive(Clone, Default)]
pub(crate) struct SkillMap {
    mappings: BTreeMap<String, String>,
    digests: BTreeMap<String, String>,
}

#[derive(Clone, Copy)]
pub(crate) enum SkillPreparation<'a> {
    Current,
    Bound(&'a SkillMap),
    Recovery(&'a SkillMap),
}

struct Bundle {
    root: PathBuf,
    files: Vec<SkillFile>,
    digest: String,
}

impl SkillMap {
    pub(crate) async fn prepare(
        engine: &Codex,
        remote: &Remote,
        home: &Path,
        progress: &(dyn Fn(PrepareEvent) + Send + Sync),
        preparation: SkillPreparation<'_>,
    ) -> Result<Self> {
        progress(PrepareEvent::Stage(PrepareStage::PrepareSkills));
        let bundles = scan(engine.skill_catalog(home).await?, preparation)?;
        let mut map = Self::default();
        for (path, bundle) in bundles {
            let Bundle {
                root,
                files,
                digest,
            } = bundle;
            let prepared = remote
                .call(Request::PrepareSkill {
                    digest: digest.clone(),
                    files: files.clone(),
                })
                .await?;
            let destination = prepared["path"]
                .as_str()
                .ok_or(ClientError::RemoteResponse)?;
            let installed = if prepared["ready"] == true {
                destination.to_owned()
            } else {
                progress(PrepareEvent::Stage(PrepareStage::PrepareSkills));
                let total = files.iter().map(|f| f.size).sum();
                let mut completed = 0;
                for file in &files {
                    remote
                        .ssh
                        .upload(
                            &remote.server.endpoint,
                            &root.join(&file.path),
                            &format!("{destination}/{}", file.path),
                            |bytes, _| {
                                progress(PrepareEvent::Transfer(TransferProgress {
                                    kind: TransferKind::Upload,
                                    transferred_bytes: completed + bytes,
                                    total_bytes: Some(total),
                                }))
                            },
                        )
                        .await?;
                    completed += file.size;
                }
                let result = remote
                    .call(Request::CommitSkill {
                        stage: prepared["stage"]
                            .as_str()
                            .ok_or(ClientError::RemoteResponse)?
                            .into(),
                        digest: digest.clone(),
                    })
                    .await?;
                result["path"]
                    .as_str()
                    .ok_or(ClientError::RemoteResponse)?
                    .into()
            };
            map.mappings
                .insert(path.clone(), format!("{installed}/SKILL.md"));
            map.digests.insert(path, digest);
        }
        Ok(map)
    }

    pub(crate) fn mappings(&self) -> &BTreeMap<String, String> {
        &self.mappings
    }

    pub(crate) fn changed_since(&self, previous: &Self) -> bool {
        previous
            .digests
            .iter()
            .any(|(path, digest)| self.digests.get(path) != Some(digest))
    }

    pub(crate) fn instructions(&self) -> String {
        if self.mappings.is_empty() {
            return String::new();
        }
        let mappings = self
            .mappings
            .iter()
            .map(|(local, remote)| format!("{} => {}", json!(local), json!(remote)))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "Local Skill resources prepared for this session are available in the remote environment. These mappings do not enable Skills; Codex controls the enabled catalog. For instructions and scripts from these skills, resolve relative resources against the corresponding remote directory. Do not install dependencies implicitly.\n{mappings}"
        )
    }
}

// Scan before making any remote changes so invalid bundles cannot cause partial preparation.
fn scan(
    catalog: BTreeMap<PathBuf, bool>,
    preparation: SkillPreparation<'_>,
) -> Result<BTreeMap<String, Bundle>> {
    let previous = match preparation {
        SkillPreparation::Current => None,
        SkillPreparation::Bound(skills) | SkillPreparation::Recovery(skills) => Some(skills),
    };
    let recovering = matches!(preparation, SkillPreparation::Recovery(_));
    let mut paths: BTreeSet<_> = catalog
        .iter()
        .filter(|(_, enabled)| **enabled)
        .map(|(path, _)| path.clone())
        .collect();
    if let Some(previous) = previous {
        paths.extend(
            previous
                .digests
                .keys()
                .map(PathBuf::from)
                .filter(|path| !recovering || catalog.get(path) != Some(&false)),
        );
    }
    let mut bundles = BTreeMap::new();
    for path in paths {
        // Plugins may appear after skills/list returns. Retain an omitted resource
        // only if it still matches the one that was already prepared for this session.
        let omitted = recovering && !catalog.contains_key(&path);
        let bundle = match Bundle::read(&path) {
            Ok(Some(bundle)) => bundle,
            Ok(None) => continue,
            Err(_) if omitted => continue,
            Err(error) => return Err(error),
        };
        let key = path.to_string_lossy().into_owned();
        if omitted && previous.and_then(|map| map.digests.get(&key)) != Some(&bundle.digest) {
            continue;
        }
        bundles.insert(key, bundle);
    }
    if let SkillPreparation::Bound(expected) = preparation {
        for (path, digest) in &expected.digests {
            if bundles
                .get(path)
                .is_none_or(|bundle| &bundle.digest != digest)
            {
                return Err(remote_codex_protocol::Fault::new(
                    "SKILLS_CHANGED",
                    &format!(
                        "previously prepared Skill resources changed or became unavailable at {}; exit and resume this session to apply the current resources",
                        json!(path)
                    ),
                )
                .into());
            }
        }
    }
    Ok(bundles)
}

impl Bundle {
    fn read(path: &Path) -> Result<Option<Self>> {
        if !path.is_absolute() || !path.is_file() {
            return Ok(None);
        }
        let Some(root) = path.parent() else {
            return Ok(None);
        };
        let root = root.canonicalize()?;
        let files = manifest(&root)?;
        let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&files)?));
        Ok(Some(Self {
            root,
            files,
            digest,
        }))
    }
}

fn manifest(root: &Path) -> Result<Vec<SkillFile>> {
    let mut stack = vec![root.to_path_buf()];
    let mut files = Vec::new();
    let mut total = 0;
    while let Some(directory) = stack.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if excluded(&name) {
                continue;
            }
            // Symlinked resources are not copied, including links within the root:
            // the bundle's behavior must not depend on a link changing mid-upload.
            if remote_codex_platform::fs::is_link(&metadata) {
                return Err(ClientError::Argument(
                    "enabled Skill contains a symbolic link; replace it with a regular resource before remote execution",
                ));
            }
            if metadata.is_dir() {
                stack.push(path);
                if stack.len() > 500 {
                    return Err(ClientError::Argument("Skill directory is too large"));
                }
                continue;
            }
            if !metadata.is_file() {
                return Err(ClientError::Argument(
                    "Skill contains a non-regular resource",
                ));
            }
            total += metadata.len();
            if total > 16 * 1024 * 1024 || files.len() >= 500 {
                return Err(ClientError::Argument("Skill exceeds 16 MiB or 500 files"));
            }
            let bytes = std::fs::read(&path)?;
            let relative = remote_codex_platform::fs::relative_posix(
                path.strip_prefix(root)
                    .map_err(|_| ClientError::PrivatePath)?,
            )?;
            files.push(SkillFile {
                path: relative,
                size: bytes.len() as u64,
                sha256: format!("{:x}", Sha256::digest(bytes)),
                executable: remote_codex_platform::fs::mode(&metadata) & 0o111 != 0,
            });
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

fn excluded(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "target"
            | "__pycache__"
            | "auth.json"
            | "credentials.json"
            | ".DS_Store"
    ) || name.starts_with(".env")
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
}

#[cfg(test)]
mod tests;
