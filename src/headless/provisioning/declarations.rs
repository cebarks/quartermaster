//! Independent effective SPT declarations, including untracked server mods.
use super::{
    inventory::{portable, verify_tracked, BundleFact, Facts, TrackedFact, Witness},
    *,
};

fn declaration_path(layers: &LayeredFiles, name: &str) -> Result<Option<PathBuf>> {
    let path = portable(name)?;
    let components: Vec<_> = name.split('/').collect();
    if components.len() >= 5
        && components[1].eq_ignore_ascii_case("user")
        && components[2].eq_ignore_ascii_case("mods")
    {
        let declaration =
            components.len() == 5 && components[4].eq_ignore_ascii_case("bundles.json");
        let payload = components.len() > 5 && components[4].eq_ignore_ascii_case("bundles");
        if declaration || payload {
            anyhow::ensure!(
                crate::spt::layout::server_mod_suffix(name).is_some()
                    && components[4]
                        == if declaration {
                            "bundles.json"
                        } else {
                            "bundles"
                        },
                "aliased tracked bundle declaration or payload locator"
            );
        }
    }
    let Some(suffix) = crate::spt::layout::server_mod_suffix(name) else {
        return Ok(None);
    };
    let parts: Vec<_> = suffix.split('/').collect();
    if (parts.len() == 2 && parts[1] == "bundles.json")
        || (parts.len() > 2 && parts[1] == "bundles")
    {
        return Ok(Some(
            Path::new(layers.runtime_layout().directory())
                .join("user/mods")
                .join(parts[0])
                .join("bundles.json"),
        ));
    }
    // Reject aliases that look like declaration metadata instead of silently skipping them.
    anyhow::ensure!(
        path.file_name()
            .is_none_or(|name| !name.eq_ignore_ascii_case("bundles.json")),
        "unsupported tracked bundle declaration locator"
    );
    Ok(None)
}

fn candidates(layers: &LayeredFiles, facts: &Facts) -> Result<BTreeSet<PathBuf>> {
    let mut candidates = layers.declaration_candidates()?;
    for row in &facts.tracked {
        if let Some(path) = declaration_path(layers, &row.path)? {
            candidates.insert(path);
        }
    }
    for path in facts.previous.keys().chain(facts.sealed_removals.keys()) {
        if let Some(declaration) = declaration_path(
            layers,
            path.to_str().context("non-UTF8 historical declaration")?,
        )? {
            candidates.insert(declaration);
        }
    }
    super::inventory::validate_namespace(
        candidates
            .iter()
            .chain(facts.previous.keys())
            .chain(facts.sealed_removals.keys())
            .map(PathBuf::as_path),
    )
    .context("aliased bundle declarations")?;
    Ok(candidates)
}

type Claims<'a> = BTreeMap<PathBuf, Vec<&'a TrackedFact>>;

fn claims<'a>(layers: &LayeredFiles, facts: &'a Facts) -> Claims<'a> {
    let mut claims: Claims<'_> = BTreeMap::new();
    for row in &facts.tracked {
        claims
            .entry(PathBuf::from(layers.runtime_layout().mod_path(&row.path)))
            .or_default()
            .push(row);
    }
    claims
}

fn verify_rows(
    claims: &Claims<'_>,
    facts: &Facts,
    path: &Path,
    digests: &FileDigests,
) -> Result<()> {
    for row in claims.get(path).into_iter().flatten() {
        anyhow::ensure!(
            facts.enabled(row),
            "unexplained inactive bundle declaration or payload"
        );
        verify_tracked(row, digests)?;
    }
    Ok(())
}

pub(super) fn expected_bundles(layers: &LayeredFiles, facts: &Facts) -> Result<Vec<BundleFact>> {
    layers.validate_publication_namespace()?;
    let mut bundles = BTreeMap::<String, BundleFact>::new();
    let mut aliases = BTreeSet::new();
    let runtime = layers.runtime_layout().directory();
    let claims = claims(layers, facts);
    for declaration in candidates(layers, facts)? {
        let name = declaration
            .to_str()
            .context("non-UTF8 bundle declaration")?;
        portable(name)?;
        anyhow::ensure!(
            aliases.insert(name.to_lowercase()),
            "aliased bundle declarations"
        );
        let rows = claims.get(&declaration).map_or(&[][..], Vec::as_slice);
        if facts.sealed_removals.contains_key(&declaration) {
            anyhow::ensure!(
                rows.iter().all(|row| !facts.enabled(row)),
                "sealed declaration removal conflicts with enabled ownership"
            );
            super::inventory::removal_witness(layers, facts, &declaration, false)?;
            continue;
        }
        let found = layers.read_exact_source(&declaration, false)?;
        let Some((_, mut file)) = found else {
            anyhow::ensure!(
                !rows.is_empty() && rows.iter().all(|r| !facts.enabled(r)),
                "missing expected bundle declaration"
            );
            continue;
        };
        anyhow::ensure!(
            rows.iter().all(|r| facts.enabled(r)),
            "unexplained inactive bundle declaration"
        );
        let identity = crate::spt::scoped::PublicationIdentity::from_file(&file)?;
        let keys = crate::convoy::declared_bundle_keys(&mut file)
            .with_context(|| format!("invalid bundle declaration {}", declaration.display()))?;
        let digests = digest_file(file.try_clone()?)?;
        verify_rows(&claims, facts, &declaration, &digests)?;
        anyhow::ensure!(
            identity == crate::spt::scoped::PublicationIdentity::from_file(&file)?,
            "bundle declaration changed while reading"
        );
        let mod_directory = declaration
            .parent()
            .context("missing bundle mod directory")?;
        let mod_path = mod_directory
            .strip_prefix(runtime)?
            .to_str()
            .context("non-UTF8 bundle mod directory")?
            .to_owned();
        let mut declared = BTreeSet::new();
        for key in keys {
            portable(&key)?;
            anyhow::ensure!(
                declared.insert(key.to_lowercase()),
                "duplicate or aliased declared bundle key"
            );
            let source = mod_directory.join("bundles").join(&key);
            anyhow::ensure!(
                !facts.sealed_removals.contains_key(&source),
                "active declaration references removed bundle source"
            );
            let (layer, file) = layers
                .read_exact_source(&source, false)?
                .context("missing declared bundle source")?;
            let identity = crate::spt::scoped::PublicationIdentity::from_file(&file)?;
            let digests = digest_file(file.try_clone()?)?;
            verify_rows(&claims, facts, &source, &digests)?;
            anyhow::ensure!(
                identity == crate::spt::scoped::PublicationIdentity::from_file(&file)?,
                "bundle source changed while reading"
            );
            let fact = BundleFact {
                mod_path: mod_path.clone(),
                key: key.clone(),
                crc32: digests.crc,
                size: digests.size,
                sha256: digests.sha256,
                source,
                layer,
                contributors: BTreeSet::from([declaration.clone()]),
            };
            anyhow::ensure!(
                bundles.insert(key.to_lowercase(), fact).is_none(),
                "conflicting global bundle key"
            );
        }
    }
    let declared_sources: BTreeSet<_> = bundles.values().map(|bundle| &bundle.source).collect();
    for row in facts.tracked.iter().filter(|row| facts.enabled(row)) {
        let Some(suffix) = crate::spt::layout::server_mod_suffix(&row.path) else {
            continue;
        };
        if suffix.split('/').nth(1) == Some("bundles") {
            let expected = PathBuf::from(layers.runtime_layout().mod_path(&row.path));
            anyhow::ensure!(
                declared_sources.contains(&expected),
                "tracked bundle is missing from effective declaration"
            );
        }
    }
    super::inventory::validate_namespace(bundles.values().map(|bundle| Path::new(&bundle.key)))?;
    layers.verify_identity()?;
    let mut result: Vec<_> = bundles.into_values().collect();
    result.sort();
    Ok(result)
}

/// Includes empty declarations: their SHA-256 and layer are evidence too.
pub(super) fn witnesses(layers: &LayeredFiles, facts: &Facts) -> Result<Vec<Witness>> {
    let mut witnesses = Vec::new();
    for source in candidates(layers, facts)? {
        if facts.sealed_removals.contains_key(&source) {
            if let Some(witness) = super::inventory::removal_witness(layers, facts, &source, false)?
            {
                witnesses.push(witness);
            }
            continue;
        }
        if let Some((layer, file)) = layers.read_exact_source(&source, false)? {
            let identity = crate::spt::scoped::PublicationIdentity::from_file(&file)?;
            let digests = digest_file(file.try_clone()?)?;
            anyhow::ensure!(
                identity == crate::spt::scoped::PublicationIdentity::from_file(&file)?,
                "declaration witness changed while hashing"
            );
            witnesses.push(Witness {
                source,
                layer,
                identity,
                sha256: digests.sha256,
            });
        }
    }
    Ok(witnesses)
}
