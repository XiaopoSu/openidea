use super::*;

/// Only a normal non-test launch may retry with sealed native output. A retry
/// calls ServiceBuild::build directly so an unsupported archive cannot recurse.
pub(super) fn build(
    service: &ServiceBuild,
    module: &Path,
    test: bool,
    include_provided: bool,
    kind: compile::BuildKind,
    cancel: &CancellationToken,
    on_event: &(dyn Fn(BuildEvent) + Sync),
) -> IdeResult<Option<LaunchOutputs>> {
    let target = Target::Launch { module, test, include_provided };
    let Some(built) = service.with(module, |build| build.build(target, kind, cancel, on_event)) else {
        return Ok(None);
    };
    if let Ok(Built::Unsupported(reason)) = &built
        && reason.contains(ide_build::jbuild::LINKED_ARCHIVE_NEEDS_PACKAGE)
        && kind == compile::BuildKind::Build
        && !test
    {
        return native_archive_launch(service, module, include_provided, cancel, on_event);
    }
    ServiceBuild::finish(module, built, on_event)
}

/// Recover a native launch that needs archive artifacts. Build eligible
/// producer modules with the same Java service first, then use Maven for
/// packaging. Neither stage is allowed to publish stale outputs.
fn native_archive_launch(
    service: &ServiceBuild,
    module: &Path,
    include_provided: bool,
    cancel: &CancellationToken,
    on_event: &(dyn Fn(BuildEvent) + Sync),
) -> IdeResult<Option<LaunchOutputs>> {
    let mut ready = std::collections::BTreeMap::new();
    let mut written = Vec::new();
    for candidate in compile::linked_native_candidates(service.root, service.model, module, false)? {
        let mut seals = Vec::new();
        for producer in &candidate.modules {
            if cancel.is_cancelled() {
                return Err(IdeError::cancelled());
            }
            let result =
                service.with(producer, |builder| -> IdeResult<Option<(compile::NativePackageInputs, Vec<PathBuf>)>> {
                    let target = Target::Launch { module: producer, test: false, include_provided: false };
                    let Built::Done(outputs) = builder.build(target, compile::BuildKind::Build, cancel, on_event)?
                    else {
                        return Ok(None);
                    };
                    if outputs.failure.is_some() {
                        return Ok(None);
                    }
                    let Some(set) =
                        builder.recorded_source_sets(producer, false).and_then(|sets| sets.into_iter().next())
                    else {
                        return Ok(None);
                    };
                    if !set.compiler.as_ref().is_some_and(|c| c.skip != Some(true)) {
                        return Ok(None);
                    }
                    let Some(seal) =
                        compile::NativePackageInputs::seal(producer, &set.source_roots, &set.output, cancel)?
                    else {
                        return Ok(None);
                    };
                    Ok(Some((seal, outputs.written_classes)))
                });
            match result {
                Some(Ok(Some((seal, classes)))) => {
                    seals.push(seal);
                    written.extend(classes);
                }
                Some(Err(e)) if e.kind == ErrorKind::Cancelled => return Err(e),
                _ => break,
            }
        }
        if seals.len() == candidate.modules.len() {
            ready.insert(candidate.reactor, seals);
        }
    }
    let mut model = (*service.model).clone();
    let local_repo = ide_sdk::apply::maven_local_repository(service.root, service.settings);
    let linked = compile::prepare_linked_launch_with_native(
        service.root,
        (service.cache, local_repo),
        &mut model,
        &[module.to_path_buf()],
        false,
        compile::BuildKind::Build,
        cancel,
        on_event,
        &ready,
    )?;
    if linked.is_none() {
        return Ok(None);
    }
    let prepared = ServiceBuild { model: &model, ..*service };
    let mut result = prepared.build(
        Target::Launch { module, test: false, include_provided },
        compile::BuildKind::Build,
        cancel,
        on_event,
    )?;
    if let Some(outputs) = &mut result {
        outputs.written_classes.extend(written);
        outputs.written_classes.sort();
        outputs.written_classes.dedup();
    }
    Ok(result)
}
