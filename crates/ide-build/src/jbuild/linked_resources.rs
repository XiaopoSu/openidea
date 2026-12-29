//! Native resource synchronization for the explicit, unclassified Maven unpack
//! goals recognized by BuildModel. It is not a substitute for Maven packaging.
use super::*;
use std::fs;
use std::io::Read;

mod development;

/// Resolve resource-only producers after compilation, once per consumer output tree.
pub(super) fn sync_projects(
    projects: &[(&ProjectModel, bool)],
    nest: &Nesting,
    linked: &[Linked],
    dir: &Path,
    cancel: &CancellationToken,
    on_event: &(dyn Fn(BuildEvent) + Sync),
) -> IdeResult<Option<String>> {
    if nest.cyclic {
        return Ok(Some(LINKED_ARCHIVE_NEEDS_PACKAGE.into()));
    }
    let producers: Vec<&ProjectModel> = nest
        .models
        .values()
        .flat_map(|m| &m.projects)
        .filter(|p| {
            linked.iter().any(|l| {
                l.main == p.main.output && l.coordinates == format!("{}:{}:{}", p.group_id, p.artifact_id, p.version)
            })
        })
        .collect();
    let mut synced = BTreeSet::new();
    for (project, _) in projects {
        if project.linked_unpack.is_empty() || !synced.insert(&project.dir) {
            continue;
        }
        let state = state_path(dir, project, false, "linked-unpack-owned");
        let includes_tests = projects.iter().any(|(p, test)| *test && p.dir == project.dir);
        let allow_defer = nest.development_unpack.allows_deferral(includes_tests);
        match sync(project, &producers, &state, cancel, allow_defer)? {
            SyncOutcome::NeedsArchive => return Ok(Some(LINKED_ARCHIVE_NEEDS_PACKAGE.into())),
            SyncOutcome::Unsupported(reason) => return Ok(Some(reason.into())),
            SyncOutcome::Synced { changed, deferred } => {
                if deferred != 0 {
                    on_event(BuildEvent::Output {
                        text: format!(
                            "Using linked class directories, deferring archive unpack to Maven packaging ({deferred} tasks)\n"
                        ),
                        stderr: false,
                    });
                }
                on_event(BuildEvent::Output {
                    text: format!("Linked Maven resources: {changed} file changes (native outputs)\n"),
                    stderr: false,
                });
            }
        }
    }
    Ok(None)
}

enum Input {
    File(PathBuf),
    Metadata(Vec<u8>),
}

impl Input {
    fn bytes(&self) -> IdeResult<Vec<u8>> {
        match self {
            Self::File(path) => Ok(fs::read(path)?),
            Self::Metadata(bytes) => Ok(bytes.clone()),
        }
    }
}

fn patterns(value: &str) -> impl Iterator<Item = &str> {
    value.split(',').map(str::trim).filter(|s| !s.is_empty())
}

fn selected(includes: &str, excludes: &str, path: &str) -> bool {
    (patterns(includes).next().is_none() || patterns(includes).any(|p| ant_match(p, path)))
        && !patterns(excludes).any(|p| ant_match(p, path))
}

fn zip_bytes(archive: &mut zip::ZipArchive<fs::File>, name: &str) -> Option<Vec<u8>> {
    let mut entry = archive.by_name(name).ok()?;
    let mut result = Vec::new();
    entry.read_to_end(&mut result).ok()?;
    Some(result)
}

fn metadata_paths(producer: &ProjectModel) -> [String; 3] {
    let prefix = format!("META-INF/maven/{}/{}", producer.group_id, producer.artifact_id);
    ["META-INF/MANIFEST.MF".into(), format!("{prefix}/pom.xml"), format!("{prefix}/pom.properties")]
}

/// An ordinary Maven JAR's archive-only metadata cannot be inferred from classes.
/// If the consumer selects it, reuse an actual main JAR's metadata only when its
/// embedded POM still matches the producer. A cold/changed/custom archive stays
/// on the normal Maven path. No stale class bytes from this JAR reach javac.
fn metadata(
    producer: &ProjectModel,
    projection: &model::JarProjection,
    task: &model::LinkedUnpack,
) -> Option<Vec<(String, Input)>> {
    let [manifest, pom, properties] = metadata_paths(producer);
    let paths = [manifest.as_str(), pom.as_str(), properties.as_str()];
    if !paths.iter().any(|name| selected(&task.includes, &task.excludes, name)) {
        return Some(Vec::new());
    }
    let file = fs::File::open(&projection.archive).ok()?;
    let mut zip = zip::ZipArchive::new(file).ok()?;
    if zip_bytes(&mut zip, &pom)? != fs::read(&projection.pom).ok()? {
        return None;
    }
    // Authored manifest/descriptor files need Maven to merge them.
    if paths.iter().any(|name| producer.main.output.join(name).is_file()) {
        return None;
    }
    let mut result = Vec::new();
    for name in paths {
        if selected(&task.includes, &task.excludes, name) {
            result.push((name.to_owned(), Input::Metadata(zip_bytes(&mut zip, name)?)));
        }
    }
    Some(result)
}

#[cfg(windows)]
fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

/// Resolve a path for cross-path overlap checks, including destinations that do
/// not yet exist (canonicalize the deepest existing ancestor, then append the tail).
pub(super) fn resolved_path(path: &Path) -> Option<PathBuf> {
    if let Ok(real) = ide_core::canonicalize(path) {
        return Some(real);
    }
    let mut tail = Vec::new();
    let mut current = path;
    loop {
        if current.as_os_str().is_empty() {
            return None;
        }
        if let Ok(real) = ide_core::canonicalize(current) {
            let mut resolved = real;
            for component in tail.into_iter().rev() {
                match component {
                    std::path::Component::Normal(part) => resolved.push(part),
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        resolved.pop();
                    }
                    _ => return None,
                }
            }
            return Some(resolved);
        }
        let name = current.components().next_back()?;
        tail.push(name);
        current = current.parent()?;
    }
}

/// Restrict changes to a project-owned output folder. Never follow a destination
/// symlink/junction, even when a stale cache record points at it.
struct SafePaths {
    project: PathBuf,
    base: Option<PathBuf>,
    verified_dirs: HashSet<PathBuf>,
}

impl SafePaths {
    fn new(project: &Path) -> Self {
        Self {
            project: project.to_path_buf(),
            base: ide_core::canonicalize(project).ok(),
            verified_dirs: HashSet::new(),
        }
    }

    fn canonical_child(&self, path: &Path) -> Option<PathBuf> {
        let base = self.base.as_ref()?;
        let relative = path.strip_prefix(&self.project).ok()?;
        let mut resolved = base.clone();
        for component in relative.components() {
            match component {
                std::path::Component::Normal(part) => resolved.push(part),
                std::path::Component::CurDir => {}
                _ => return None,
            }
        }
        Some(resolved)
    }

    fn check(&mut self, path: &Path) -> bool {
        let Some(base) = &self.base else { return false };
        let Ok(relative) = path.strip_prefix(&self.project) else { return false };
        if relative.as_os_str().is_empty() {
            return false;
        }
        let mut current = self.project.clone();
        let mut components = relative.components().peekable();
        while let Some(component) = components.next() {
            let std::path::Component::Normal(part) = component else { return false };
            current.push(part);
            let is_leaf = components.peek().is_none();
            if !is_leaf && self.verified_dirs.contains(&current) {
                continue;
            }
            match fs::symlink_metadata(&current) {
                Ok(meta) => {
                    if is_symlink_or_reparse(&meta)
                        || (!is_leaf && !meta.is_dir())
                        || ide_core::canonicalize(&current).ok().is_none_or(|resolved| {
                            current.strip_prefix(&self.project).ok().is_none_or(|rel| resolved != base.join(rel))
                        })
                    {
                        return false;
                    }
                    if meta.is_dir() {
                        self.verified_dirs.insert(current.clone());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return false,
            }
        }
        true
    }
}

fn safe_path(project: &Path, path: &Path) -> bool {
    SafePaths::new(project).check(path)
}

fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SyncOutcome {
    Synced {
        changed: usize,
        deferred: usize,
    },
    /// A real archive is required. In a normal developer launch, only *this*
    /// reason may permit deferral, after all other preflight checks succeed.
    NeedsArchive,
    /// Unsafe, missing, ambiguous, or structurally conflicting inputs. Never
    /// reinterpret these as optional deployment resources.
    Unsupported(&'static str),
}

fn path_starts_with(path: &Path, prefix: &Path) -> bool {
    let mut a = path.components();
    for b in prefix.components() {
        let Some(part) = a.next() else { return false };
        #[cfg(windows)]
        let same = part.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase();
        #[cfg(not(windows))]
        let same = part == b;
        if !same {
            return false;
        }
    }
    true
}

fn overlaps(a: &Path, b: &Path) -> bool {
    path_starts_with(a, b) || path_starts_with(b, a)
}

/// Validate every selected file before making writes or deciding to defer.
/// The ordinary source walker intentionally tolerates unreadable/linked source
/// folders. Unpack must not mistake a partial walk for an empty archive and
/// remove files, so use a strict walk of this producer's output instead.
fn selected_files(
    producer: &ProjectModel,
    task: &model::LinkedUnpack,
    safe: &mut SafePaths,
    cancel: &CancellationToken,
) -> IdeResult<Result<Vec<(PathBuf, Input)>, &'static str>> {
    let output = &producer.main.output;
    let dest = &task.output_directory;
    let Some(canonical) = ide_core::canonicalize(output).ok() else {
        return Ok(Err("Linked unpack producer output is unavailable"));
    };
    if !output.is_dir() || is_symlink_or_reparse(&fs::symlink_metadata(output)?) {
        return Ok(Err("Unsafe linked unpack producer output"));
    }
    let canonical_dest = safe.canonical_child(dest);
    if !safe.check(dest)
        || (dest.exists() && !dest.is_dir())
        || canonical_dest.is_none_or(|dest| overlaps(&canonical, &dest))
    {
        return Ok(Err("Unsafe or conflicting linked unpack destination"));
    }
    let selected_path = |path: &str| {
        producer
            .jar_projection
            .as_ref()
            .is_none_or(|projection| selected(&projection.includes, &projection.excludes, path))
            && selected(&task.includes, &task.excludes, path)
    };
    let mut pending = vec![output.clone()];
    let mut files = Vec::new();
    while let Some(dir) = pending.pop() {
        if cancel.is_cancelled() {
            return Err(IdeError::cancelled());
        }
        for entry in fs::read_dir(dir)? {
            if cancel.is_cancelled() {
                return Err(IdeError::cancelled());
            }
            let entry = entry?;
            let path = entry.path();
            let relative = path.strip_prefix(output).expect("entry under producer output");
            let name = relative.to_string_lossy().replace('\\', "/");
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                // A linked directory can contain selected descendants. A missing
                // target is not proof that the archive contains no selected file.
                if selected_path(&name) || fs::metadata(&path).map_or(true, |meta| meta.is_dir()) {
                    return Ok(Err("Linked unpack selected a symbolic link"));
                }
                continue;
            }
            if kind.is_dir() {
                if ide_core::canonicalize(&path).ok().as_ref() != Some(&canonical.join(relative)) {
                    return Ok(Err("Unsafe linked unpack producer directory"));
                }
                pending.push(path);
            } else if selected_path(&name) {
                if !kind.is_file() || ide_core::canonicalize(&path).ok().as_ref() != Some(&canonical.join(relative)) {
                    return Ok(Err("Unsafe linked unpack producer file"));
                }
                let target = dest.join(relative);
                if !safe.check(&target) || target.is_dir() {
                    return Ok(Err("Unsafe or conflicting linked unpack destination file"));
                }
                files.push((target, Input::File(path)));
            }
        }
    }
    // Check even generated metadata destinations when the archive does not yet
    // exist, rather than silently accepting a known destination conflict.
    for name in metadata_paths(producer) {
        if selected(&task.includes, &task.excludes, &name) {
            let target = dest.join(name);
            if !safe.check(&target) || target.is_dir() {
                return Ok(Err("Unsafe or conflicting linked unpack metadata destination"));
            }
        }
    }
    Ok(Ok(files))
}

/// Sync the ordinary projected tasks in declaration order. Only the tasks
/// whose archive projection/metadata is unavailable can be deferred, and only
/// if their destination is disjoint from every task being synchronized. A
/// shared tree may contain overriding archive entries, so never guess at its
/// final contents by copying a subset of the tasks. Resource removals affect
/// files previously written by this task, not independently modified files.
pub(super) fn sync(
    consumer: &ProjectModel,
    producers: &[&ProjectModel],
    state: &Path,
    cancel: &CancellationToken,
    allow_defer: bool,
) -> IdeResult<SyncOutcome> {
    if consumer.linked_unpack.is_empty() {
        return Ok(SyncOutcome::Synced { changed: 0, deferred: 0 });
    }
    let mut desired = BTreeMap::<PathBuf, Input>::new();
    let mut roots = Vec::new();
    let mut resolved_roots = Vec::new();
    let mut deferred = Vec::new();
    let mut resolved_deferred = Vec::new();
    let mut safe = SafePaths::new(&consumer.dir);
    for task in &consumer.linked_unpack {
        if cancel.is_cancelled() {
            return Err(IdeError::cancelled());
        }
        let mut matches = producers
            .iter()
            .copied()
            .filter(|p| format!("{}:{}:{}", p.group_id, p.artifact_id, p.version) == task.coordinates);
        let Some(producer) = matches.next() else { return Ok(SyncOutcome::NeedsArchive) };
        if matches.next().is_some() {
            return Ok(SyncOutcome::Unsupported("Ambiguous linked unpack producer"));
        }
        let mut files = match selected_files(producer, task, &mut safe, cancel)? {
            Ok(files) => files,
            Err(reason) => return Ok(SyncOutcome::Unsupported(reason)),
        };
        let Some(resolved_dest) = safe.canonical_child(&task.output_directory) else {
            return Ok(SyncOutcome::Unsupported("Unsafe or conflicting linked unpack destination"));
        };
        let archive_metadata =
            producer.jar_projection.as_ref().and_then(|projection| metadata(producer, projection, task));
        let Some(archive_metadata) = archive_metadata else {
            if !allow_defer || !development::can_defer(consumer, producer, task) {
                return Ok(SyncOutcome::NeedsArchive);
            }
            deferred.push(task.output_directory.clone());
            resolved_deferred.push(resolved_dest);
            continue;
        };
        roots.push(task.output_directory.clone());
        resolved_roots.push(resolved_dest);
        files.extend(archive_metadata.into_iter().map(|(name, input)| (task.output_directory.join(name), input)));
        desired.extend(files);
    }
    if resolved_deferred.iter().any(|dest| resolved_roots.iter().any(|root| overlaps(dest, root))) {
        return Ok(SyncOutcome::NeedsArchive);
    }
    // Every planned path was already checked by `selected_files` (safety and
    // existing directory conflicts). Check only cross-task ancestor/descendant
    // conflicts (e.g. a file named config and config/a.xml), stopping at the
    // consumer root. Actual writes and removals still re-run `safe_path`.
    if desired.keys().any(|path| {
        path.ancestors()
            .skip(1)
            .take_while(|parent| *parent != consumer.dir && parent.starts_with(&consumer.dir))
            .any(|parent| desired.contains_key(parent))
    }) {
        return Ok(SyncOutcome::Unsupported("Unsafe or conflicting linked unpack planned outputs"));
    }
    // No synchronization has occurred. Keep the ownership manifest intact so
    // a later real projection can still remove obsolete owned files.
    if roots.is_empty() {
        return Ok(SyncOutcome::Synced { changed: 0, deferred: deferred.len() });
    }
    let previous: BTreeMap<PathBuf, String> =
        fs::read(state).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
    let mut current = BTreeMap::new();
    let mut writes = 0;
    for (path, input) in desired {
        if cancel.is_cancelled() {
            return Err(IdeError::cancelled());
        }
        let bytes = input.bytes()?;
        let hash = digest(&bytes);
        // Equal bytes alone do not transfer ownership from another Maven goal.
        let unchanged = match fs::read(&path) {
            Ok(old) => digest(&old) == hash,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        if unchanged {
            if previous.get(&path) == Some(&hash) {
                current.insert(path, hash);
            }
            continue;
        }
        let parent = path.parent().ok_or_else(|| IdeError::invalid("Unpack output has no directory"))?;
        fs::create_dir_all(parent)?;
        if !safe_path(&consumer.dir, &path) {
            return Err(IdeError::invalid("Unsafe linked resource output"));
        }
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        use std::io::Write;
        tmp.write_all(&bytes)?;
        ide_core::replace::persist(tmp, &path).map_err(IdeError::from)?;
        writes += 1;
        current.insert(path, hash);
    }
    for (old, hash) in previous {
        // A deferred task's files still belong to its previous synchronization.
        // Do not delete them or forget the ownership information on this launch.
        if deferred.iter().any(|root| old.starts_with(root)) {
            current.insert(old, hash);
            continue;
        }
        if current.contains_key(&old)
            || !roots.iter().any(|root| old.starts_with(root))
            || !safe_path(&consumer.dir, &old)
        {
            continue;
        }
        if fs::read(&old).ok().is_some_and(|bytes| digest(&bytes) == hash) {
            fs::remove_file(&old)?;
            writes += 1;
        }
    }
    model::write_json(state, &current)?;
    Ok(SyncOutcome::Synced { changed: writes, deferred: deferred.len() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synced(changed: usize) -> SyncOutcome {
        SyncOutcome::Synced { changed, deferred: 0 }
    }

    #[test]
    fn resource_projection_ignores_class_edits_and_respects_both_filters() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let producer_dir = root.join("core");
        let classes = producer_dir.join("target/classes");
        let app = root.join("app");
        let out = app.join("target/static");
        fs::create_dir_all(classes.join("config")).unwrap();
        fs::create_dir_all(classes.join("com")).unwrap();
        fs::create_dir_all(&app).unwrap();
        fs::write(classes.join("config/readme.txt"), "first").unwrap();
        fs::write(classes.join("config/private.txt"), "not in jar").unwrap();
        fs::write(classes.join("com/C.class"), "old code").unwrap();
        let producer = ProjectModel {
            group_id: "t".into(),
            artifact_id: "core".into(),
            version: "1".into(),
            main: SourceSet { output: classes.clone(), ..Default::default() },
            jar_projection: Some(model::JarProjection { excludes: "config/private.txt".into(), ..Default::default() }),
            ..Default::default()
        };
        let consumer = ProjectModel {
            dir: app,
            linked_unpack: vec![model::LinkedUnpack {
                coordinates: "t:core:1".into(),
                output_directory: out.clone(),
                includes: "**/*".into(),
                excludes: "com/**,META-INF/**".into(),
            }],
            ..Default::default()
        };
        let state = root.join("state.json");
        // An identical file from another plugin must never become ours to delete.
        fs::create_dir_all(out.join("config")).unwrap();
        fs::write(out.join("config/shared.txt"), "shared").unwrap();
        fs::write(classes.join("config/shared.txt"), "shared").unwrap();
        let cancel = CancellationToken::new();
        assert_eq!(sync(&consumer, &[&producer], &state, &cancel, false).unwrap(), synced(1));
        assert_eq!(fs::read_to_string(out.join("config/readme.txt")).unwrap(), "first");
        assert!(!out.join("config/private.txt").exists());
        assert!(!out.join("com/C.class").exists());
        fs::remove_file(classes.join("config/shared.txt")).unwrap();
        fs::write(classes.join("com/C.class"), "changed code").unwrap();
        assert_eq!(sync(&consumer, &[&producer], &state, &cancel, false).unwrap(), synced(0));
        fs::write(classes.join("config/readme.txt"), "second").unwrap();
        fs::write(classes.join("config/new.txt"), "new").unwrap();
        assert_eq!(sync(&consumer, &[&producer], &state, &cancel, false).unwrap(), synced(2));
        fs::remove_file(classes.join("config/readme.txt")).unwrap();
        assert_eq!(sync(&consumer, &[&producer], &state, &cancel, false).unwrap(), synced(1));
        assert!(!out.join("config/readme.txt").exists());
        assert_eq!(fs::read_to_string(out.join("config/shared.txt")).unwrap(), "shared");
    }

    #[test]
    fn broad_unpack_reuses_only_current_archive_metadata_not_stale_classes() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let classes = root.join("core/target/classes");
        let app = root.join("app");
        fs::create_dir_all(&classes).unwrap();
        fs::create_dir_all(&app).unwrap();
        fs::write(classes.join("business.yml"), "current").unwrap();
        let pom = root.join("core/pom.xml");
        fs::write(&pom, "<project/>").unwrap();
        let archive = root.join("core/target/core.jar");
        let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
        for (name, contents) in [
            ("META-INF/MANIFEST.MF", "Manifest-Version: 1.0"),
            ("META-INF/maven/t/core/pom.xml", "<project/>"),
            ("META-INF/maven/t/core/pom.properties", "version=1"),
            ("business.yml", "stale"),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(contents.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        let producer = ProjectModel {
            group_id: "t".into(),
            artifact_id: "core".into(),
            version: "1".into(),
            main: SourceSet { output: classes, ..Default::default() },
            jar_projection: Some(model::JarProjection { archive, pom: pom.clone(), ..Default::default() }),
            ..Default::default()
        };
        let out = app.join("target/static");
        let consumer = ProjectModel {
            dir: app,
            linked_unpack: vec![model::LinkedUnpack {
                coordinates: "t:core:1".into(),
                output_directory: out.clone(),
                includes: "**/*".into(),
                excludes: "com/**".into(),
            }],
            ..Default::default()
        };
        let cancel = CancellationToken::new();
        let state = root.join("state.json");
        assert_eq!(sync(&consumer, &[&producer], &state, &cancel, false).unwrap(), synced(4));
        assert_eq!(fs::read_to_string(out.join("business.yml")).unwrap(), "current");
        assert_eq!(fs::read_to_string(out.join("META-INF/maven/t/core/pom.xml")).unwrap(), "<project/>");
        fs::write(&pom, "<project>edited</project>").unwrap();
        assert_eq!(sync(&consumer, &[&producer], &state, &cancel, false).unwrap(), SyncOutcome::NeedsArchive);
    }
    fn fixture_producer(root: &Path, artifact: &str, projected: bool) -> ProjectModel {
        let classes = root.join(artifact).join("target/classes");
        fs::create_dir_all(&classes).unwrap();
        fs::write(classes.join("x.txt"), artifact).unwrap();
        ProjectModel {
            group_id: "t".into(),
            artifact_id: artifact.into(),
            version: "1".into(),
            main: SourceSet { output: classes, ..Default::default() },
            jar_projection: projected.then(model::JarProjection::default),
            ..Default::default()
        }
    }

    fn fixture_task(artifact: &str, dest: PathBuf) -> model::LinkedUnpack {
        model::LinkedUnpack {
            coordinates: format!("t:{artifact}:1"),
            output_directory: dest,
            includes: "**/*".into(),
            excludes: "META-INF/**".into(),
        }
    }

    fn fixture_consumer(root: &Path, tasks: Vec<model::LinkedUnpack>) -> ProjectModel {
        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        ProjectModel {
            main: SourceSet { output: app.join("target/classes"), ..Default::default() },
            test: SourceSet { output: app.join("target/test-classes"), ..Default::default() },
            dir: app,
            linked_unpack: tasks,
            ..Default::default()
        }
    }

    #[test]
    fn archive_metadata_and_unknown_projection_require_maven_except_detached_development_launch() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut producer = fixture_producer(root, "core", false);
        let out = root.join("app/target/static");
        let mut task = fixture_task("core", out.clone());
        task.excludes.clear(); // This task also selects Maven's generated metadata.
        let mut consumer = fixture_consumer(root, vec![task]);
        let cancel = CancellationToken::new();
        let state = root.join("s");
        let call = |consumer: &ProjectModel, producer: &ProjectModel, allow_defer| {
            sync(consumer, &[producer], &state, &cancel, allow_defer).unwrap()
        };
        assert_eq!(call(&consumer, &producer, false), SyncOutcome::NeedsArchive);
        assert_eq!(call(&consumer, &producer, true), SyncOutcome::NeedsArchive);
        producer.jar_projection = Some(model::JarProjection::default());
        assert_eq!(call(&consumer, &producer, false), SyncOutcome::NeedsArchive);
        assert_eq!(call(&consumer, &producer, true), SyncOutcome::NeedsArchive);
        assert!(!out.exists());
        consumer.main.runtime_classpath.push(producer.main.output.clone());
        assert_eq!(call(&consumer, &producer, false), SyncOutcome::NeedsArchive);
        assert_eq!(call(&consumer, &producer, true), SyncOutcome::Synced { changed: 0, deferred: 1 });
        assert!(matches!(
            sync(&consumer, &[&producer, &producer], &state, &cancel, true).unwrap(),
            SyncOutcome::Unsupported(_)
        ));
        consumer.test.classpath.push(out.join("lib"));
        assert_eq!(call(&consumer, &producer, true), SyncOutcome::NeedsArchive);
        consumer.test.classpath.clear();
        consumer.main.compiler =
            Some(model::CompilerConfig { processor_path: Some(vec![out.join("processor.jar")]), ..Default::default() });
        assert_eq!(call(&consumer, &producer, true), SyncOutcome::NeedsArchive);
        assert!(!out.exists());
    }

    #[test]
    fn linked_unpack_ordinary_tasks_still_sync_beside_deferred_archive_tasks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let plain = fixture_producer(root, "plain", true);
        let mut archive = fixture_producer(root, "archive", true);
        let regular_out = root.join("app/target/regular");
        let archive_out = root.join("app/target/deployment");
        let mut consumer = fixture_consumer(
            root,
            vec![fixture_task("plain", regular_out.clone()), fixture_task("archive", archive_out.clone())],
        );
        consumer.main.runtime_classpath.push(archive.main.output.clone());
        let state = root.join("s");
        let cancel = CancellationToken::new();
        assert_eq!(sync(&consumer, &[&plain, &archive], &state, &cancel, false).unwrap(), synced(2));
        // Producer archive semantics change. Its previous file and ownership are
        // left alone, while an independent, still projectable task updates.
        archive.jar_projection = None;
        fs::write(plain.main.output.join("x.txt"), "updated").unwrap();
        fs::remove_file(archive.main.output.join("x.txt")).unwrap();
        assert_eq!(
            sync(&consumer, &[&plain, &archive], &state, &cancel, true).unwrap(),
            SyncOutcome::Synced { changed: 1, deferred: 1 }
        );
        assert_eq!(fs::read_to_string(regular_out.join("x.txt")).unwrap(), "updated");
        assert_eq!(fs::read_to_string(archive_out.join("x.txt")).unwrap(), "archive");
        let modified = fs::metadata(regular_out.join("x.txt")).unwrap().modified().unwrap();
        assert_eq!(
            sync(&consumer, &[&plain, &archive], &state, &cancel, true).unwrap(),
            SyncOutcome::Synced { changed: 0, deferred: 1 }
        );
        assert_eq!(modified, fs::metadata(regular_out.join("x.txt")).unwrap().modified().unwrap());
        // When a projection becomes possible again, obsolete owned files are
        // still removed (the deferred task did not discard its manifest).
        archive.jar_projection = Some(model::JarProjection::default());
        assert_eq!(sync(&consumer, &[&plain, &archive], &state, &cancel, false).unwrap(), synced(1));
        assert!(!archive_out.join("x.txt").exists());
        // An archive-only task shares a destination with the ordinary task. Its
        // unknown entries could override files; don't partially synchronize.
        archive.jar_projection = None;
        consumer.linked_unpack[1].output_directory = regular_out.clone();
        fs::write(plain.main.output.join("x.txt"), "should not overwrite").unwrap();
        assert_eq!(sync(&consumer, &[&plain, &archive], &state, &cancel, true).unwrap(), SyncOutcome::NeedsArchive);
        assert_eq!(fs::read_to_string(regular_out.join("x.txt")).unwrap(), "updated");
    }

    #[test]
    fn linked_unpack_shared_detached_destination_can_defer_only_archive_tasks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let first = fixture_producer(root, "first", false);
        let second = fixture_producer(root, "second", false);
        let out = root.join("app/target/deployment");
        let mut consumer =
            fixture_consumer(root, vec![fixture_task("first", out.clone()), fixture_task("second", out.clone())]);
        consumer.main.runtime_classpath.extend([first.main.output.clone(), second.main.output.clone()]);
        let state = root.join("s");
        let cancel = CancellationToken::new();
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("x.txt"), "previous deployment").unwrap();
        let modified = fs::metadata(out.join("x.txt")).unwrap().modified().unwrap();
        assert_eq!(
            sync(&consumer, &[&first, &second], &state, &cancel, true).unwrap(),
            SyncOutcome::Synced { changed: 0, deferred: 2 }
        );
        assert_eq!(sync(&consumer, &[&first, &second], &state, &cancel, false).unwrap(), SyncOutcome::NeedsArchive);
        assert_eq!(fs::read_to_string(out.join("x.txt")).unwrap(), "previous deployment");
        assert_eq!(modified, fs::metadata(out.join("x.txt")).unwrap().modified().unwrap());
        assert!(!state.exists());
        consumer.main.runtime_classpath.pop();
        assert_eq!(sync(&consumer, &[&first, &second], &state, &cancel, true).unwrap(), SyncOutcome::NeedsArchive);
    }

    #[test]
    fn linked_unpack_conflicting_files_and_paths_never_defer() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let archive = fixture_producer(root, "archive", false);
        let out = root.join("app/target/deployment");
        let mut consumer = fixture_consumer(root, vec![fixture_task("archive", out.clone())]);
        consumer.main.runtime_classpath.push(archive.main.output.clone());
        let state = root.join("s");
        let cancel = CancellationToken::new();
        assert_eq!(
            sync(&consumer, &[&archive], &state, &cancel, true).unwrap(),
            SyncOutcome::Synced { changed: 0, deferred: 1 }
        );
        fs::create_dir_all(out.join("x.txt")).unwrap();
        assert!(matches!(sync(&consumer, &[&archive], &state, &cancel, true).unwrap(), SyncOutcome::Unsupported(_)));
        fs::create_dir_all(archive.main.output.join("config")).unwrap();
        fs::write(archive.main.output.join("config/value.xml"), "resource").unwrap();
        fs::write(out.join("config"), "not a directory").unwrap();
        assert!(matches!(sync(&consumer, &[&archive], &state, &cancel, true).unwrap(), SyncOutcome::Unsupported(_)));
        consumer.linked_unpack[0].output_directory = root.join("outside");
        assert!(matches!(sync(&consumer, &[&archive], &state, &cancel, true).unwrap(), SyncOutcome::Unsupported(_)));
        assert!(!root.join("outside").exists());
    }

    #[cfg(unix)]
    #[test]
    fn linked_unpack_selected_symlink_is_not_a_deferable_archive_requirement() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let archive = fixture_producer(root, "archive", false);
        let out = root.join("app/target/deployment");
        let mut consumer = fixture_consumer(root, vec![fixture_task("archive", out.clone())]);
        consumer.main.runtime_classpath.push(archive.main.output.clone());
        std::os::unix::fs::symlink(archive.main.output.join("x.txt"), archive.main.output.join("linked.txt")).unwrap();
        assert!(matches!(
            sync(&consumer, &[&archive], &root.join("s"), &CancellationToken::new(), true).unwrap(),
            SyncOutcome::Unsupported(_)
        ));
        assert!(!out.exists());
    }

    #[test]
    fn linked_unpack_policy_allows_project_compilation_and_ordinary_application_launch() {
        let path = Path::new("module");
        let launch = |test| Target::Launch { module: path, test, include_provided: false };
        let app = development_unpack(launch(false), BuildKind::Build);
        assert!(app.allows_deferral(false));
        assert!(!app.allows_deferral(true));
        for tests in [false, true] {
            let allows = |target, kind| development_unpack(target, kind).allows_deferral(tests);
            assert!(!allows(launch(true), BuildKind::Build));
            assert!(!allows(launch(false), BuildKind::Rebuild));
            assert!(!allows(Target::Module(path), BuildKind::Build));
            assert!(!allows(Target::File(path), BuildKind::Build));
            assert!(allows(Target::Project, BuildKind::Build));
            assert!(allows(Target::Project, BuildKind::Rebuild));
            assert!(!allows(Target::Project, BuildKind::Artifacts));
        }
    }

    #[test]
    fn linked_unpack_defer_detects_non_lexical_path_overlap() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let archive = fixture_producer(root, "archive", false);
        let out = root.join("app/target/deployment");
        let mut consumer = fixture_consumer(root, vec![fixture_task("archive", out.clone())]);
        consumer.main.runtime_classpath.push(archive.main.output.clone());
        let aliased = root.join("app/target/other/../deployment/lib");
        consumer.test.classpath.push(aliased);
        assert!(!development::can_defer(&consumer, &archive, &consumer.linked_unpack[0]));
        assert_eq!(
            sync(&consumer, &[&archive], &root.join("s"), &CancellationToken::new(), true).unwrap(),
            SyncOutcome::NeedsArchive
        );
        #[cfg(windows)]
        {
            consumer.test.classpath.clear();
            consumer.test.classpath.push(root.join("app/target/DEPLOYMENT/lib"));
            assert!(!development::can_defer(&consumer, &archive, &consumer.linked_unpack[0]));
        }
    }
}
