package ai.openidea.javac.maven;

import static ai.openidea.javac.maven.BuildModel.COMPILER;
import static ai.openidea.javac.maven.BuildModel.JAR;
import static ai.openidea.javac.maven.BuildModel.RESOURCES;
import static ai.openidea.javac.maven.BuildModel.SHADE;
import static ai.openidea.javac.maven.BuildModel.get;
import static ai.openidea.javac.maven.BuildModel.goal;
import static ai.openidea.javac.maven.BuildModel.phase;

import java.io.File;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import org.apache.maven.execution.MavenSession;
import org.apache.maven.execution.ProjectExecutionEvent;
import org.apache.maven.execution.scope.internal.MojoExecutionScope;
import org.apache.maven.model.Plugin;
import org.apache.maven.model.PluginExecution;
import org.apache.maven.model.Resource;
import org.apache.maven.plugin.BuildPluginManager;
import org.apache.maven.plugin.MavenPluginManager;
import org.apache.maven.plugin.Mojo;
import org.apache.maven.plugin.MojoExecution;
import org.apache.maven.project.MavenProject;
import org.codehaus.plexus.util.xml.Xpp3Dom;

/** Defers only workspace resources that can be copied from native outputs without changing Maven semantics. */
final class LinkedUnpack {
    private LinkedUnpack() {}

    /** Before the lifecycle starts Maven has not seeded the project-scoped Mojo dependencies yet. */
    private static final class Inspection implements AutoCloseable {
        private final MojoExecutionScope scope;
        private final MavenPluginManager plugins;
        private final MojoExecution execution;
        private Mojo mojo;

        @SuppressWarnings("deprecation")
        Inspection(MavenSession session, MavenPluginManager plugins, MojoExecution execution) throws Exception {
            this.plugins = plugins;
            this.execution = execution;
            scope = session.getContainer().lookup(MojoExecutionScope.class);
            scope.enter();
        }

        Mojo configure(MavenSession session, MavenProject project) throws Exception {
            scope.seed(MavenProject.class, project);
            scope.seed(MojoExecution.class, execution);
            mojo = plugins.getConfiguredMojo(Mojo.class, session, execution);
            return mojo;
        }

        @Override public void close() throws org.apache.maven.plugin.MojoExecutionException {
            try {
                if (mojo != null) plugins.releaseMojo(mojo, execution);
            } finally {
                scope.exit();
            }
        }
    }

    static final String LINKED_UNPACK = "openidea.linkedUnpack";
    private static final String UNPACK = "org.apache.maven.plugins:maven-dependency-plugin:unpack";

    /** In the IDE model preparation only, defer explicit unclassified linked-JAR resource
     * extraction until after jbuild has refreshed the producer outputs. Never change the real
     * Maven lifecycle. Unknown configurations and actual archive consumers stay with Maven. */
    static void defer(ProjectExecutionEvent event, LinkedWorkspace workspace,
                      MavenPluginManager plugins, BuildPluginManager buildPlugins) {
        MavenSession session = event.getSession();
        if (!session.getUserProperties().containsKey("openidea.build.model")
                || !session.getUserProperties().containsKey("openidea.build.workspace")
                || session.getRequest().getDegreeOfConcurrency() != 1) return;
        MavenProject project = event.getProject();
        List<MojoExecution> plan = event.getExecutionPlan();
        List<MojoExecution> deferred = new ArrayList<>();
        List<Map<String, String>> tasks = new ArrayList<>();
        try {
            for (MojoExecution execution : plan) {
                if (!UNPACK.equals(goal(execution))) {
                    // A subsequent arbitrary plugin might read the unpacked files during prepare.
                    // Only the ordinary resource goals (whose inputs are checked below) may follow.
                    if (!deferred.isEmpty() && !goal(execution).startsWith(RESOURCES + ":")) return;
                    continue;
                }
                if (!"process-resources".equals(phase(execution))) return;
                buildPlugins.getPluginRealm(session, execution.getMojoDescriptor().getPluginDescriptor());
                try (Inspection inspection = new Inspection(session, plugins, execution)) {
                    Mojo mojo = inspection.configure(session, project);
                    if (Boolean.TRUE.equals(get(mojo, "skip"))) return;
                    Object mappers = get(mojo, "fileMappers");
                    if (mappers != null && !((mappers instanceof Object[] && ((Object[]) mappers).length == 0)
                            || (mappers instanceof Collection && ((Collection<?>) mappers).isEmpty()))) return;
                    Object items = get(mojo, "artifactItems");
                    if (!(items instanceof Collection) || ((Collection<?>) items).isEmpty()) return;
                    for (Object item : (Collection<?>) items) {
                        String group = text(get(item, "groupId"));
                        String artifact = text(get(item, "artifactId"));
                        String version = text(get(item, "version"));
                        String type = text(get(item, "type"));
                        String classifier = text(get(item, "classifier"));
                        if (group.isEmpty() || artifact.isEmpty() || version.isEmpty()
                                || (!type.isEmpty() && !"jar".equals(type)) || !classifier.isEmpty()) return;
                        String gav = group + ":" + artifact + ":" + version;
                        if (workspace.nativeMain(gav) == null) return;
                        Object output = get(item, "outputDirectory");
                        if (output == null) output = get(mojo, "outputDirectory");
                        if (!(output instanceof File)) return;
                        Path dest = ((File) output).getCanonicalFile().toPath();
                        Path build = new File(project.getBuild().getDirectory()).getCanonicalFile().toPath();
                        Path base = project.getBasedir().getCanonicalFile().toPath();
                        if (!build.startsWith(base) || !dest.startsWith(build) || dest.equals(build)) return;
                        // Do not defer a task if it feeds the compiler or resource processor during prepare.
                        for (String source : project.getCompileSourceRoots())
                            if (overlaps(dest, new File(source).getCanonicalFile().toPath())) return;
                        for (String source : project.getTestCompileSourceRoots())
                            if (overlaps(dest, new File(source).getCanonicalFile().toPath())) return;
                        for (Resource resource : project.getResources())
                            if (overlaps(dest, new File(resource.getDirectory()).getCanonicalFile().toPath())) return;
                        for (Resource resource : project.getTestResources())
                            if (overlaps(dest, new File(resource.getDirectory()).getCanonicalFile().toPath())) return;
                        if (overlaps(dest, new File(project.getBuild().getOutputDirectory()).getCanonicalFile().toPath())
                                || overlaps(dest, new File(project.getBuild().getTestOutputDirectory()).getCanonicalFile().toPath())) return;
                        Map<String, String> task = new LinkedHashMap<>();
                        task.put("coordinates", gav);
                        task.put("outputDirectory", dest.toString());
                        String includes = text(get(item, "includes"));
                        String excludes = text(get(item, "excludes"));
                        task.put("includes", includes.isEmpty() ? text(get(mojo, "includes")) : includes);
                        task.put("excludes", excludes.isEmpty() ? text(get(mojo, "excludes")) : excludes);
                        tasks.add(task);
                    }
                }
                deferred.add(execution);
            }
            if (deferred.isEmpty()) return;
            // Check explicitly configured resources: copy-resources can have different roots
            // from project.getResources(). A later resource goal may also target the same folder.
            for (MojoExecution execution : plan) {
                if (!goal(execution).startsWith(RESOURCES + ":")) continue;
                buildPlugins.getPluginRealm(session, execution.getMojoDescriptor().getPluginDescriptor());
                try (Inspection inspection = new Inspection(session, plugins, execution)) {
                    Mojo mojo = inspection.configure(session, project);
                    Object inputs = get(mojo, "resources");
                    Object output = get(mojo, "outputDirectory");
                    for (Map<String, String> task : tasks) {
                        Path dest = new File(task.get("outputDirectory")).toPath();
                        if (output instanceof File && overlaps(dest, ((File) output).getCanonicalFile().toPath())) return;
                        if (inputs instanceof Collection) for (Object entry : (Collection<?>) inputs) {
                            if (!(entry instanceof Resource)) return;
                            if (overlaps(dest, new File(((Resource) entry).getDirectory()).getCanonicalFile().toPath())) return;
                        }
                    }
                }
            }
            // Commit all-or-nothing: a mixed or unsupported execution must run unchanged.
            plan.removeAll(deferred);
            project.setContextValue(LINKED_UNPACK, tasks);
        } catch (Exception | LinkageError unavailable) {
            // Maven retains the original execution plan on unsupported runtimes.
            org.slf4j.LoggerFactory.getLogger(LinkedUnpack.class).debug(
                    "Leaving resource unpack to Maven for {}", project.getArtifactId(), unavailable);
        }
    }

    private static boolean overlaps(Path a, Path b) {
        return a.startsWith(b) || b.startsWith(a);
    }

    private static String text(Object field) {
        return field == null ? "" : field.toString().trim();
    }

    /** Projection of a normal main JAR. A custom archive/transform is intentionally not inferred. */
    static Map<String, String> jarProjection(MavenProject project) {
        if (!"jar".equals(project.getPackaging())) return null;
        for (Plugin plugin : project.getBuildPlugins()) {
            String id = plugin.getKey();
            if (SHADE.equals(id) || "org.springframework.boot:spring-boot-maven-plugin".equals(id)
                    || "org.apache.felix:maven-bundle-plugin".equals(id)) return null;
            // Unknown package-phase executions may replace or transform the primary artifact.
            for (PluginExecution execution : plugin.getExecutions()) {
                if (!"package".equals(execution.getPhase()) && execution.getPhase() != null) continue;
                if (execution.getPhase() == null && (COMPILER.equals(id) || RESOURCES.equals(id))) continue;
                if (!JAR.equals(id) && !"org.apache.maven.plugins:maven-assembly-plugin".equals(id)
                        && !"org.apache.maven.plugins:maven-source-plugin".equals(id)
                        && !"org.apache.maven.plugins:maven-javadoc-plugin".equals(id)) return null;
                if ("org.apache.maven.plugins:maven-assembly-plugin".equals(id)) {
                    Xpp3Dom cfg = (Xpp3Dom) execution.getConfiguration();
                    Xpp3Dom base = (Xpp3Dom) plugin.getConfiguration();
                    for (Xpp3Dom config : Arrays.asList(cfg, base)) if (config != null) {
                        Xpp3Dom append = config.getChild("appendAssemblyId");
                        if (append != null && !"true".equals(append.getValue())) return null;
                    }
                }
            }
        }
        Plugin jar = project.getPlugin(JAR);
        Xpp3Dom config = jar == null || jar.getConfiguration() == null
                ? new Xpp3Dom("configuration") : new Xpp3Dom((Xpp3Dom) jar.getConfiguration());
        if (jar != null) for (PluginExecution execution : jar.getExecutions()) {
            if (!execution.getGoals().contains("jar")) continue;
            Xpp3Dom local = execution.getConfiguration() == null ? new Xpp3Dom("configuration") : (Xpp3Dom) execution.getConfiguration();
            Xpp3Dom classifier = local.getChild("classifier");
            if (classifier != null && classifier.getValue() != null && !classifier.getValue().isEmpty()) continue;
            if (!"default-jar".equals(execution.getId())) return null;
            config = Xpp3Dom.mergeXpp3Dom(new Xpp3Dom(local), config);
        }
        for (Xpp3Dom child : config.getChildren()) {
            if (!Arrays.asList("includes", "excludes", "forceCreation", "skipIfEmpty", "outputTimestamp").contains(child.getName()))
                return null;
        }
        Map<String, String> result = new LinkedHashMap<>();
        result.put("archive", new File(project.getBuild().getDirectory(), project.getBuild().getFinalName() + ".jar").getAbsolutePath());
        result.put("pom", project.getFile().getAbsolutePath());
        for (String name : Arrays.asList("includes", "excludes")) {
            Xpp3Dom patterns = config.getChild(name);
            List<String> values = new ArrayList<>();
            if (patterns != null) for (Xpp3Dom pattern : patterns.getChildren()) {
                String value = pattern.getValue();
                if (value == null || value.contains("${") || value.contains(",")) return null;
                values.add(value);
            }
            result.put(name, String.join(",", values));
        }
        return result;
    }
}
