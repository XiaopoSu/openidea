use super::{ProjectModel, model, overlaps, resolved_path};
use std::path::Path;

/// BuildModel excludes source and resource roots. Recheck the prepared model as well:
/// only detached deployment outputs may be left for packaging during project
/// compilation or an ordinary application launch.
pub(super) fn can_defer(consumer: &ProjectModel, producer: &ProjectModel, task: &model::LinkedUnpack) -> bool {
    let Some(dest) = resolved_path(&task.output_directory) else { return false };
    let Some(producer_output) = resolved_path(&producer.main.output) else { return false };
    let separate = |path: &Path| resolved_path(path).is_some_and(|resolved| !overlaps(&resolved, &dest));
    consumer.main.runtime_classpath.iter().any(|entry| resolved_path(entry).as_ref() == Some(&producer_output))
        && !overlaps(&producer_output, &dest)
        && [&consumer.main, &consumer.test].iter().all(|set| {
            separate(&set.output)
                && set.source_roots.iter().all(|path| separate(path))
                && set.resources.iter().all(|resource| separate(&resource.directory))
                && set.classpath.iter().chain(&set.runtime_classpath).all(|path| separate(path))
                && set.compiler.iter().all(|compiler| {
                    compiler.generated_sources_directory.iter().all(|path| separate(path))
                        && compiler.processor_path.iter().flatten().all(|path| separate(path))
                })
        })
}
