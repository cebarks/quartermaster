use super::*;
use crate::headless::{
    provisioning::inventory::Role,
    publication::{self, CertifiedInput, PriorCertification},
};
use crate::spt::scoped::ScopedDir;
use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

#[cfg(test)]
use hash_review::sha256;

const FORMAT: &str = "quma-headless-generation-v1";
const RECORD_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Receipt {
    version: u32,
    id: String,
    key: String,
    lineage: String,
    revision: i64,
    certificate: String,
    layout: String,
    eft_version: String,
    launch_eligible: bool,
    files: Vec<Entry>,
    defaults: Vec<Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct DesiredRecord {
    version: u32,
    generation: String,
    certificate: String,
    lineage: String,
    revision: i64,
    defaults: Vec<Entry>,
}

fn prior_path(dirs: &QumaDirs) -> PathBuf {
    policy(dirs).join("generations/prior.json")
}

fn desired_path(dirs: &QumaDirs) -> PathBuf {
    policy(dirs).join("generations/current.json")
}

pub(crate) fn prior(dirs: &QumaDirs) -> Result<Option<PriorCertification>> {
    read_json(&prior_path(dirs))
}

fn manifest_path(dirs: &QumaDirs, id: &str) -> PathBuf {
    generations(dirs).join(id).join("manifest.json")
}

fn generation_from_input(input: &CertifiedInput, id: String) -> Result<Generation> {
    anyhow::ensure!(
        input.observation.complete,
        "publication inventory is incomplete"
    );
    let observation = &input.observation;
    let layers: std::collections::HashMap<_, _> = observation
        .witnesses
        .iter()
        .map(|w| ((&w.source, &w.sha256), w.layer))
        .collect();
    let entries=|items:&BTreeMap<PathBuf,crate::headless::provisioning::PublishedFile>| -> Result<Vec<Entry>> {
        items.iter().map(|(path,published)| {
            relative(path)?;
            relative(&published.source)?;
            let role=observation.roles.get(path).context("published destination has no certified role")?;
            let layer=*layers.get(&(&published.source,&published.digest)).context("published source has no matching certified layer witness")?;
            Ok(Entry{path:path.clone(),role:role_name(*role).to_owned(),sha256:published.digest.clone(),size:published.size,source:published.source.clone(),layer})
        }).collect()
    };
    let files = entries(&observation.inventory.files)?;
    let defaults = entries(&observation.defaults)?;
    let mut generation = Generation {
        id,
        key: String::new(),
        lineage: input.stamp.lineage.clone(),
        revision: input.stamp.revision,
        certificate: digest(&input.digest),
        files,
        defaults,
        launch_eligible: input.observation.launch_eligible,
        eft_version: input.observation.eft_version.clone(),
        layout: input.observation.layout.clone(),
    };
    generation.key = payload_key_for(&generation);
    Ok(generation)
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::Plugin => "plugin",
        Role::Patcher => "patcher",
        Role::Managed => "managed",
        Role::Bundle => "bundle",
        Role::Default => "default",
    }
}

fn payload_key_for(generation: &Generation) -> String {
    let mut hasher = Sha256::new();
    frame(&mut hasher, FORMAT.as_bytes());
    frame(&mut hasher, generation.layout.as_bytes());
    frame(&mut hasher, generation.eft_version.as_bytes());
    for file in &generation.files {
        frame(&mut hasher, file.role.as_bytes());
        frame(&mut hasher, file.path.as_os_str().as_encoded_bytes());
        frame(&mut hasher, &file.size.to_le_bytes());
        frame(&mut hasher, file.sha256.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

fn frame(hasher: &mut Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value);
}

pub(crate) fn project(input: &CertifiedInput) -> Result<Generation> {
    generation_from_input(input, token())
}

pub(crate) fn payload_key(input: &CertifiedInput) -> Result<String> {
    Ok(generation_from_input(input, String::new())?.key)
}

fn receipt(generation: &Generation) -> Receipt {
    Receipt {
        version: RECORD_VERSION,
        id: generation.id.clone(),
        key: generation.key.clone(),
        lineage: generation.lineage.clone(),
        revision: generation.revision,
        certificate: generation.certificate.clone(),
        layout: generation.layout.clone(),
        eft_version: generation.eft_version.clone(),
        launch_eligible: generation.launch_eligible,
        files: generation.files.clone(),
        defaults: generation.defaults.clone(),
    }
}

fn from_receipt(receipt: Receipt) -> Generation {
    Generation {
        id: receipt.id,
        key: receipt.key,
        lineage: receipt.lineage,
        revision: receipt.revision,
        certificate: receipt.certificate,
        files: receipt.files,
        defaults: receipt.defaults,
        launch_eligible: receipt.launch_eligible,
        eft_version: receipt.eft_version,
        layout: receipt.layout,
    }
}

pub(crate) fn receipt_path(dirs: &QumaDirs, id: &str) -> PathBuf {
    policy(dirs).join(format!("generations/receipts/{id}.json"))
}

/// A change signal only. Preparation reopens and verifies the actual generation.
pub(crate) fn selector(dirs: &QumaDirs) -> Result<Option<Selection>> {
    Ok(
        read_json::<DesiredRecord>(&desired_path(dirs))?.map(|record| Selection {
            id: record.generation,
            certificate: record.certificate,
            lineage: record.lineage,
            revision: record.revision,
        }),
    )
}

pub(crate) fn desired(dirs: &QumaDirs) -> Result<Option<Generation>> {
    let Some(record) = read_json::<DesiredRecord>(&desired_path(dirs))? else {
        return Ok(None);
    };
    anyhow::ensure!(
        record.version == RECORD_VERSION,
        "unsupported desired generation record"
    );
    let mut generation = reopen(dirs, &record.generation)?;
    anyhow::ensure!(
        generation.lineage == record.lineage,
        "desired generation receipt does not match selected lineage"
    );
    generation.certificate = record.certificate;
    generation.revision = record.revision;
    generation.defaults = record.defaults;
    Ok(Some(generation))
}

pub(crate) fn reopen(dirs: &QumaDirs, id: &str) -> Result<Generation> {
    anyhow::ensure!(valid_id(id), "invalid generation id");
    let receipt_doc: Receipt =
        read_json(&receipt_path(dirs, id))?.context("generation receipt missing")?;
    anyhow::ensure!(
        receipt_doc.version == RECORD_VERSION && receipt_doc.id == id,
        "generation receipt identity mismatch"
    );
    let generation = from_receipt(receipt_doc);
    anyhow::ensure!(
        generation.key == payload_key_for(&generation),
        "generation payload key mismatch"
    );
    let manifest: Receipt =
        read_json(&manifest_path(dirs, id))?.context("generation manifest missing")?;
    anyhow::ensure!(
        manifest == receipt(&generation),
        "generation manifest differs from receipt"
    );
    verify_tree(dirs, &generation)?;
    Ok(generation)
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn verify_tree(dirs: &QumaDirs, generation: &Generation) -> Result<()> {
    let root = tree(dirs, &generation.id);
    for entry in &generation.files {
        relative(&entry.path)?;
        let path = root.join(&entry.path);
        let metadata = fs::symlink_metadata(&path)?;
        anyhow::ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "generation member is not a regular file"
        );
        anyhow::ensure!(
            metadata.len() == entry.size,
            "generation member size drift: {}",
            entry.path.display()
        );
        anyhow::ensure!(
            sha256(&path)? == entry.sha256,
            "generation member digest drift: {}",
            entry.path.display()
        );
        anyhow::ensure!(
            metadata.permissions().mode() & 0o222 == 0,
            "generation member is writable: {}",
            entry.path.display()
        );
    }
    let listed: std::collections::BTreeSet<_> = generation
        .files
        .iter()
        .map(|file| file.path.clone())
        .collect();
    let actual = walk_files(&root)?;
    anyhow::ensure!(listed == actual, "generation tree membership drift");
    Ok(())
}

fn walk_files(root: &Path) -> Result<std::collections::BTreeSet<PathBuf>> {
    let mut files = std::collections::BTreeSet::new();
    if !root.exists() {
        bail!("generation tree missing");
    }
    let mut pending = vec![PathBuf::new()];
    while let Some(relative_dir) = pending.pop() {
        for item in fs::read_dir(root.join(&relative_dir))? {
            let item = item?;
            let name = item.file_name();
            let relative = relative_dir.join(name);
            let metadata = fs::symlink_metadata(item.path())?;
            anyhow::ensure!(
                !metadata.file_type().is_symlink(),
                "generation contains a symlink"
            );
            if metadata.is_dir() {
                pending.push(relative);
            } else {
                anyhow::ensure!(metadata.is_file(), "generation contains a non-file member");
                files.insert(relative);
            }
        }
    }
    Ok(files)
}

pub(crate) async fn revalidate(ctx: Context<'_>, t: &T, generation: &Generation) -> Result<()> {
    let prior: Option<PriorCertification> = read_json(&prior_path(ctx.dirs))?;
    let src = ctx.source();
    let input = publication::capture_with_prior(&src, t, prior.as_ref()).await?;
    anyhow::ensure!(
        input.stamp.lineage == generation.lineage
            && input.stamp.revision == generation.revision
            && digest(&input.digest) == generation.certificate,
        "desired source certification changed"
    );
    anyhow::ensure!(
        payload_key(&input)? == generation.key,
        "desired payload changed"
    );
    input.revalidate(&src, t).await?;
    verify_tree(ctx.dirs, generation)
}

pub(crate) async fn publish(ctx: Context<'_>, t: &T) -> Result<Generation> {
    t.validate(ctx.dirs)?;
    let prior: Option<PriorCertification> = read_json(&prior_path(ctx.dirs))?;
    let src = ctx.source();
    let mut input = publication::capture_with_prior(&src, t, prior.as_ref()).await?;
    // Admission will use the new prior and a cleared boot fence. Both are
    // digest inputs, so certify against that same state before selecting it.
    let committed_prior = PriorCertification::from_certified(&input);
    if input.fence_evidence.is_some() || prior.as_ref() != Some(&committed_prior) {
        input.revalidate(&src, t).await?;
        input = publication::capture_with_prior(&src, t, Some(&committed_prior)).await?;
        ensure!(
            PriorCertification::from_certified(&input) == committed_prior,
            "source changed while sealing generation"
        );
    }
    let mut generation = project(&input)?;
    anyhow::ensure!(
        generation.launch_eligible,
        "certified inventory is not launch eligible"
    );

    if let Some(existing) = find_reusable(ctx.dirs, &generation)? {
        generation.id = existing.id;
    } else {
        build_tree(ctx.dirs, &src, t, &input, &generation).await?;
    }
    input.revalidate(&src, t).await?;
    reopen(ctx.dirs, &generation.id)?;
    let desired_record = DesiredRecord {
        version: RECORD_VERSION,
        generation: generation.id.clone(),
        certificate: generation.certificate.clone(),
        lineage: generation.lineage.clone(),
        revision: generation.revision,
        defaults: generation.defaults.clone(),
    };
    if prior.as_ref() != Some(&committed_prior) {
        write_json(&prior_path(ctx.dirs), &committed_prior)?;
    }
    if read_json::<DesiredRecord>(&desired_path(ctx.dirs))?.as_ref() != Some(&desired_record) {
        write_json(&desired_path(ctx.dirs), &desired_record)?;
    }
    Ok(generation)
}

fn find_reusable(dirs: &QumaDirs, candidate: &Generation) -> Result<Option<Generation>> {
    let root = generations(dirs);
    if !root.exists() {
        return Ok(None);
    }
    for item in fs::read_dir(root)? {
        let item = item?;
        if !item.file_type()?.is_dir() || !valid_id(&item.file_name().to_string_lossy()) {
            continue;
        }
        let id = item.file_name().to_string_lossy().into_owned();
        let receipt_doc = match read_json::<Receipt>(&receipt_path(dirs, &id)) {
            Ok(Some(value)) => value,
            _ => continue,
        };
        if receipt_doc.version != RECORD_VERSION
            || receipt_doc.id != id
            || receipt_doc.lineage != candidate.lineage
            || receipt_doc.key != candidate.key
            || !projected_files_equal(&receipt_doc.files, &candidate.files)
        {
            continue;
        }
        // Metadata only rejects; reopen and compare again before admitting reuse.
        let existing = match reopen(dirs, &id) {
            Ok(value) => value,
            Err(_) => continue,
        };
        if existing.lineage == candidate.lineage
            && existing.key == candidate.key
            && projected_files_equal(&existing.files, &candidate.files)
        {
            return Ok(Some(existing));
        }
    }
    Ok(None)
}

fn projected_files_equal(left: &[Entry], right: &[Entry]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(a, b)| {
            a.path == b.path && a.role == b.role && a.sha256 == b.sha256 && a.size == b.size
        })
}

async fn build_tree(
    dirs: &QumaDirs,
    src: &crate::headless::provisioning::inventory::Source<'_>,
    t: &T,
    input: &CertifiedInput,
    generation: &Generation,
) -> Result<()> {
    let root = generations(dirs);
    fs::create_dir_all(&root)?;
    let stage = root.join(format!(".stage-{}", generation.id));
    let final_dir = root.join(&generation.id);
    anyhow::ensure!(
        !stage.exists() && !final_dir.exists(),
        "generation id collision"
    );
    fs::create_dir(&stage)?;
    let stage_tree = stage.join("tree");
    fs::create_dir(&stage_tree)?;
    for entry in &generation.files {
        t.validate(dirs)?;
        let source_path = source_path(dirs, entry)?;
        let destination = stage_tree.join(&entry.path);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let relative = source_path.strip_prefix(&dirs.root)?;
        let source = ScopedDir::open(&dirs.root)?
            .read_file_no_alias(relative)
            .with_context(|| format!("open certified source {}", entry.source.display()))?;
        let source_identity = crate::spt::scoped::PublicationIdentity::from_file(&source)?;
        anyhow::ensure!(
            source.metadata()?.len() == entry.size,
            "source size drift before projection"
        );

        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)?;
        std::io::copy(&mut source.try_clone()?, &mut output)?;
        output.sync_all()?;
        anyhow::ensure!(
            sha256(&destination)? == entry.sha256,
            "projected file digest mismatch"
        );
        anyhow::ensure!(
            crate::spt::scoped::PublicationIdentity::from_file(&source)? == source_identity,
            "certified source changed while projecting"
        );
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o444))?;
    }
    for directory in directories_bottom_up(&stage_tree)? {
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o555))?;
        File::open(&directory)?.sync_all()?;
    }
    File::open(&stage_tree)?.sync_all()?;
    input.revalidate(src, t).await?;
    let manifest = receipt(generation);
    write_json(&stage.join("manifest.json"), &manifest)?;
    File::open(&stage)?.sync_all()?;
    ScopedDir::open(&root)?.rename_noreplace(
        Path::new(stage.file_name().context("generation stage has no name")?),
        Path::new(
            final_dir
                .file_name()
                .context("generation final has no name")?,
        ),
    )?;
    File::open(&root)?.sync_all()?;
    fs::create_dir_all(
        receipt_path(dirs, &generation.id)
            .parent()
            .context("missing generation receipt parent")?,
    )?;
    write_json(&receipt_path(dirs, &generation.id), &manifest)?;
    Ok(())
}

fn directories_bottom_up(root: &Path) -> Result<Vec<PathBuf>> {
    let mut directories = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        directories.push(directory.clone());
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    directories.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    Ok(directories)
}

#[cfg(test)]
#[path = "generation/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "generation/hash_review.rs"]
mod hash_review;
