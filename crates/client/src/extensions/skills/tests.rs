use super::*;
use std::fs;

fn catalog(paths: &[&Path]) -> BTreeMap<PathBuf, bool> {
    paths
        .iter()
        .map(|path| (path.to_path_buf(), true))
        .collect()
}

fn prepared(bundles: BTreeMap<String, Bundle>) -> SkillMap {
    SkillMap {
        digests: bundles
            .into_iter()
            .map(|(path, bundle)| (path, bundle.digest))
            .collect(),
        ..SkillMap::default()
    }
}

#[test]
fn recovery_keeps_bound_resources_when_the_catalog_grows_or_omits_them() -> Result<()> {
    let root = tempfile::tempdir()?;
    let original = root.path().join("original/SKILL.md");
    fs::create_dir(original.parent().ok_or(ClientError::PrivatePath)?)?;
    fs::write(&original, "original instructions")?;
    let expected = prepared(scan(catalog(&[&original]), SkillPreparation::Current)?);
    let added = root.path().join("late-plugin/SKILL.md");
    fs::create_dir(added.parent().ok_or(ClientError::PrivatePath)?)?;
    fs::write(&added, "new plugin instructions")?;
    let recovery = SkillPreparation::Recovery(&expected);
    let expanded = scan(catalog(&[&original, &added]), recovery)?;
    assert_eq!(expanded.len(), 2);
    assert!(!prepared(expanded).changed_since(&expected));
    let omitted = scan(catalog(&[&added]), recovery)?;
    assert_eq!(omitted.len(), 2);
    assert!(!prepared(omitted).changed_since(&expected));
    fs::write(&original, "original instructions")?;
    assert!(!prepared(scan(BTreeMap::new(), recovery)?).changed_since(&expected));
    Ok(())
}

#[test]
fn recovery_reconciles_changed_disabled_and_missing_resources() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("SKILL.md");
    let script = root.path().join("run.sh");
    fs::write(&path, "instructions")?;
    fs::write(&script, "echo original")?;
    let expected = prepared(scan(catalog(&[&path]), SkillPreparation::Current)?);
    let recovery = SkillPreparation::Recovery(&expected);

    fs::write(&script, "echo modified")?;
    let refreshed = prepared(scan(catalog(&[&path]), recovery)?);
    assert_eq!(refreshed.digests.len(), 1);
    assert!(refreshed.changed_since(&expected));
    assert!(scan(BTreeMap::new(), recovery)?.is_empty());
    assert!(
        scan(catalog(&[&path]), SkillPreparation::Bound(&expected))
            .err()
            .is_some_and(|e| e.code() == "SKILLS_CHANGED"
                && e.to_string().contains(&*path.to_string_lossy()))
    );

    fs::write(&script, "echo original")?;
    let disabled = prepared(scan(BTreeMap::from([(path.clone(), false)]), recovery)?);
    assert!(disabled.digests.is_empty());
    assert!(disabled.changed_since(&expected));

    fs::remove_file(&path)?;
    let missing = prepared(scan(catalog(&[&path]), recovery)?);
    assert!(missing.digests.is_empty());
    assert!(missing.changed_since(&expected));
    Ok(())
}

#[cfg(unix)]
#[test]
fn bundle_rejects_links_and_omits_credential_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("SKILL.md"), "instructions")?;
    fs::write(root.path().join(".env"), "secret")?;
    assert_eq!(manifest(root.path())?.len(), 1);
    let path = root.path().join("SKILL.md");
    let expected = prepared(scan(catalog(&[&path]), SkillPreparation::Current)?);
    std::os::unix::fs::symlink("/etc/passwd", root.path().join("outside"))?;
    assert!(scan(catalog(&[&path]), SkillPreparation::Recovery(&expected)).is_err());
    Ok(())
}
