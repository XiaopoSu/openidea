use super::*;

#[test]
fn native_linked_resource_unpack_runs_after_jbuild_without_packaging() {
    check_native_unpack(&["core:1.0-SNAPSHOT"], APP_SRC);
}

#[test]
fn native_linked_unpack_without_a_java_dependency() {
    check_native_unpack(&[], "package a; public class A {}");
}

/// A plugin-only input needs the same incremental updates as a Java dependency.
fn check_native_unpack(deps: &[&str], source: &str) {
    let core = standalone_pom("core", "1.0-SNAPSHOT", &[]).replace(
        "</project>",
        "<build><plugins><plugin><artifactId>maven-jar-plugin</artifactId><configuration>\
         <excludes><exclude>config/private.txt</exclude></excludes></configuration></plugin></plugins></build></project>",
    );
    let app = standalone_pom("app", "1", deps).replace(
        "</project>",
        "<build><plugins><plugin><artifactId>maven-dependency-plugin</artifactId><version>3.8.1</version>\
         <executions><execution><phase>process-resources</phase><goals><goal>unpack</goal></goals><configuration>\
         <artifactItems><artifactItem><groupId>t</groupId><artifactId>core</artifactId><version>1.0-SNAPSHOT</version>\
         <type>jar</type><includes>config/**</includes><outputDirectory>${project.build.directory}/unpacked</outputDirectory>\
         </artifactItem></artifactItems></configuration></execution></executions></plugin></plugins></build></project>",
    );
    let projects = [("core", core.clone()), ("app", app)];
    let mut files = vec![SOURCES[0], (SOURCES[1].0, source)];
    files.push(("core/src/main/resources/config/public.txt", "first"));
    files.push(("core/src/main/resources/config/private.txt", "not in archive"));
    let Some(f) = workspace(&projects, &[core], &files) else { return };
    let app_dir = f.root.join("app");
    let target = Target::Launch { module: &app_dir, test: false, include_provided: false };
    let unpacked = app_dir.join("target/unpacked/config");
    f.steps();
    let build = f.build(target);
    assert_eq!(build.failure, None, "{:?}", build.messages);
    assert_eq!(fs::read_to_string(unpacked.join("public.txt")).unwrap(), "first");
    assert!(!unpacked.join("private.txt").exists());
    let steps = f.steps();
    assert!(!steps.iter().any(|s| s.contains(" package") || s.contains(" install")), "{steps:?}");
    let stamp = fs::metadata(unpacked.join("public.txt")).unwrap().modified().unwrap();
    f.write("core/src/main/java/c/C.java", &CORE_SRC.replace("workspace", "workspace 2"));
    let build = f.build(target);
    assert_eq!(build.failure, None, "{:?}", build.messages);
    assert_eq!(fs::metadata(unpacked.join("public.txt")).unwrap().modified().unwrap(), stamp);
    assert!(!f.steps().iter().any(|s| s.contains(" package") || s.contains(" install")));
    f.write("core/src/main/resources/config/public.txt", "updated");
    f.write("core/src/main/resources/config/new.txt", "new");
    let build = f.build(target);
    assert_eq!(build.failure, None, "{:?}", build.messages);
    assert_eq!(fs::read_to_string(unpacked.join("public.txt")).unwrap(), "updated");
    assert_eq!(fs::read_to_string(unpacked.join("new.txt")).unwrap(), "new");
    fs::remove_file(f.root.join("core/src/main/resources/config/public.txt")).unwrap();
    let build = f.build(target);
    assert_eq!(build.failure, None, "{:?}", build.messages);
    assert!(!unpacked.join("public.txt").exists());
    assert!(!f.steps().iter().any(|s| s.contains(" package") || s.contains(" install")));
}

#[test]
fn a_prepare_run_that_needs_a_linked_jar_as_an_archive_requires_fresh_package() {
    // `app` unpacks `core`'s jar while preparing: `core`'s classes folder is no archive.
    let core = standalone_pom("core", "1.0-SNAPSHOT", &[]);
    let app = standalone_pom("app", "1", &["core:1.0-SNAPSHOT"]).replace(
        "</project>",
        "<build><plugins><plugin><artifactId>maven-dependency-plugin</artifactId><version>3.8.1</version>\
         <executions><execution><phase>generate-sources</phase><goals><goal>unpack</goal></goals><configuration>\
         <artifactItems><artifactItem><groupId>t</groupId><artifactId>core</artifactId><version>1.0-SNAPSHOT</version>\
         </artifactItem></artifactItems><outputDirectory>${project.build.directory}/unpacked</outputDirectory>\
         </configuration></execution></executions></plugin></plugins></build></project>",
    );
    let projects = [("core", core.clone()), ("app", app)];
    let Some(f) = workspace(&projects, &[core], &SOURCES) else { return };
    let app = f.root.join("app");
    let target = Target::Launch { module: &app, test: false, include_provided: false };
    let result = f.try_build(target, &[]).unwrap();
    let Built::Unsupported(reason) = result else { panic!("must not use installed JAR: {result:?}") };
    assert!(reason.contains("freshly packaged workspace artifacts"), "{reason}");

    // The host's Maven fallback uses this same fresh manifest for compile.
    let mut model = f.model.clone();
    let cancel = CancellationToken::new();
    let repo = f.root.join(".repo");
    let file = crate::compile::linked_launch::prepare_native_test_launch(
        &f.root,
        (&f.cache, Some(repo)),
        &mut model,
        std::slice::from_ref(&app),
        false,
        BuildKind::Build,
        &cancel,
        &|_| {},
    )
    .unwrap()
    .unwrap();
    assert!(fs::read_to_string(file).unwrap().contains("t:core:1.0-SNAPSHOT\tjar\t"));
    let built =
        crate::compile::build_for_launch(&f.root, &model, &app, false, BuildKind::Build, &cancel, &|_| {}).unwrap();
    assert!(built.failure.is_none(), "{:?}", built.failure);
    let live = f.root.join("core/target/classes/c/C.class");
    let unpacked = app.join("target/unpacked/c/C.class");
    assert_eq!(fs::read(unpacked).unwrap(), fs::read(live).unwrap());
    assert_eq!(run_app(&[app.join("target/classes"), f.root.join("core/target/core-1.0-SNAPSHOT.jar")]), "workspace");
}

#[test]
#[ignore = "requires Maven and JDK on PATH"]
fn native_linked_jbuild_packages_classes_and_classifiers_without_recompiling() {
    use std::io::Read;

    let core = standalone_pom("core", "1.0-SNAPSHOT", &[]).replace(
        "</project>",
        "<build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><version>3.13.0</version></plugin><plugin><artifactId>maven-jar-plugin</artifactId><version>3.4.2</version>         <executions><execution><id>model</id><phase>package</phase><goals><goal>jar</goal></goals>         <configuration><classifier>model</classifier></configuration></execution></executions></plugin></plugins></build></project>",
    );
    let app = standalone_pom("app", "1", &["core:1.0-SNAPSHOT"]).replace(
        "</project>",
        "<build><plugins><plugin><artifactId>maven-dependency-plugin</artifactId><version>3.8.1</version>         <executions><execution><phase>process-resources</phase><goals><goal>unpack</goal></goals><configuration>         <artifactItems><artifactItem><groupId>t</groupId><artifactId>core</artifactId><version>1.0-SNAPSHOT</version><classifier>model</classifier><overWrite>true</overWrite>         </artifactItem></artifactItems><outputDirectory>${project.build.directory}/unpacked</outputDirectory><overWriteSnapshots>true</overWriteSnapshots>         </configuration></execution></executions></plugin></plugins></build></project>",
    );
    let projects = [("core", core.clone()), ("app", app)];
    let mut files = SOURCES.to_vec();
    files.push(("core/src/main/java/c/Unchanged.java", "package c; public class Unchanged {}"));
    let mut f = workspace(&projects, &[core], &files).expect("Maven/JDK fixture must run in Windows CI");
    let core_dir = f.root.join("core");
    let class = f.out("t.core/classes/c/C.class");
    let other = f.out("t.core/classes/c/Unchanged.class");
    let installed = f.root.join(".repo/t/core/1.0-SNAPSHOT/core-1.0-SNAPSHOT.jar");
    let installed_before = fs::read(&installed).unwrap();
    for (i, expected) in ["workspace", "workspace 2", "workspace 2"].iter().enumerate() {
        let other_before = fs::metadata(&other).ok().and_then(|m| m.modified().ok());
        if i == 1 {
            f.write("core/src/main/java/c/C.java", &CORE_SRC.replace("workspace", expected));
        }
        f.steps();
        let built = f.build(Target::Launch { module: &core_dir, test: false, include_provided: false });
        assert_eq!(built.failure, None, "{:?}", built.messages);
        let steps = f.steps();
        println!("Native javac steps: {steps:?}");
        if i == 1 {
            assert!(steps.iter().any(|step| step == "javac core (main, 1 of 2 files)"), "{steps:?}");
            assert!(built.written_classes.iter().any(|p| p.ends_with("c/C.class")));
            assert!(!built.written_classes.iter().any(|p| p.ends_with("c/Unchanged.class")));
            assert_eq!(other_before, fs::metadata(&other).unwrap().modified().ok());
        }
        if i == 2 {
            assert!(!steps.iter().any(|step| step.starts_with("javac ")), "{steps:?}");
            assert!(built.written_classes.is_empty(), "{:?}", built.written_classes);
        }
        let class_before = fs::metadata(&class).unwrap().modified().unwrap();
        let bytes = fs::read(&class).unwrap();
        let app = f.root.join("app");
        let set = f.java_build(&[]).recorded_source_sets(&core_dir, false).unwrap().into_iter().next().unwrap();
        let seal = crate::compile::NativePackageInputs::seal(
            &core_dir,
            &set.source_roots,
            &set.output,
            &CancellationToken::new(),
        )
        .unwrap()
        .unwrap();
        let candidates = crate::compile::linked_native_candidates(&f.root, &f.model, &app, false).unwrap();
        assert_eq!(candidates.len(), 1);
        let ready = BTreeMap::from([(candidates[0].reactor.clone(), vec![seal])]);
        let mut packaged_model = f.model.clone();
        let app_top =
            packaged_model.maven.as_mut().unwrap().projects.iter_mut().find(|p| p.artifact_id == "app").unwrap();
        app_top.options.retain(|arg| !arg.starts_with("-Dopenidea.launch.artifacts="));
        let steps = StdMutex::new(Vec::new());
        let events = |event| match event {
            BuildEvent::Step { command, .. } => steps.lock().unwrap().push(command),
            BuildEvent::Output { text, .. } => print!("{text}"),
            _ => {}
        };
        let manifest = crate::compile::prepare_linked_launch_with_native(
            &f.root,
            (&f.cache, Some(f.root.join(".repo"))),
            &mut packaged_model,
            std::slice::from_ref(&app),
            false,
            BuildKind::Build,
            &CancellationToken::new(),
            &events,
            &ready,
        )
        .unwrap()
        .unwrap();
        let commands = steps.into_inner().unwrap();
        if i == 2 {
            assert!(!commands.iter().any(|command| command.contains(" package")), "{commands:?}");
        } else {
            assert!(commands.iter().any(|command| command.contains("-Dmaven.main.skip=true")), "{commands:?}");
        }
        assert!(
            !commands.iter().any(|command| command.contains(" package") && !command.contains("-Dmaven.main.skip=true")),
            "{commands:?}"
        );
        assert_eq!(class_before, fs::metadata(&class).unwrap().modified().unwrap(), "Maven rewrote native class");
        let published = fs::read_to_string(&manifest).unwrap();
        for (suffix, key) in [("", "t:core:1.0-SNAPSHOT\tjar\t"), ("-model", "t:core:1.0-SNAPSHOT\tjar\tmodel")] {
            assert!(published.contains(key), "{published}");
            let jar = core_dir.join(format!("target/core-1.0-SNAPSHOT{suffix}.jar"));
            let mut archive = zip::ZipArchive::new(fs::File::open(jar).unwrap()).unwrap();
            let mut archived = Vec::new();
            archive.by_name("c/C.class").unwrap().read_to_end(&mut archived).unwrap();
            assert_eq!(archived, bytes, "the archive must contain the current native output");
        }
        f.model = packaged_model;
        let launch = f.launch(false);
        assert_eq!(launch.failure, None, "{:?}", launch.messages);
        assert_eq!(run_app(&launch.class_paths), *expected);
        assert_eq!(fs::read(f.root.join("app/target/unpacked/c/C.class")).unwrap(), bytes);
        assert_eq!(fs::read(&installed).unwrap(), installed_before, "must never overwrite installed JAR");
    }
}
