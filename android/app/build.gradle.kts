plugins {
    id("com.android.application")
}

// The version of the Rust part
val version = Regex("""^version = "(\d+)\.(\d+)\.(\d+)"""", RegexOption.MULTILINE)
    .find(rootProject.file("native/Cargo.toml").readText())!!.groupValues.drop(1).map(String::toInt)

// Without a key the release version is not signed, see packaging/android/build.sh
val keystore: String? = System.getenv("UXCAST_KEYSTORE")

android {
    namespace = "io.github.stsichler.uxcast"
    compileSdk = 36
    buildToolsVersion = "36.1.0"

    defaultConfig {
        applicationId = "io.github.stsichler.uxcast"
        minSdk = 29 // the first that lets apps capture sound
        targetSdk = 36
        versionCode = version.fold(0) { code, part -> code * 100 + part }
        versionName = version.joinToString(".")
    }

    if (keystore != null) {
        val key = signingConfigs.create("release") {
            storeFile = file(keystore)
            storePassword = System.getenv("UXCAST_KEYSTORE_PASSWORD")
            keyAlias = "uxcast"
            keyPassword = storePassword
        }
        buildTypes.getByName("release").signingConfig = key
    }

    // License texts, in a folder "licenses"
    providers.gradleProperty("texts").orNull?.let { sourceSets.getByName("main").assets.srcDir(it) }
}

// The Rust part, see ../native. The debug version also runs in emulators.
val phones = mapOf(
    "arm64-v8a" to "aarch64-linux-android",
    "armeabi-v7a" to "armv7-linux-androideabi",
)
val targets = mapOf(
    "debug" to phones + mapOf("x86_64" to "x86_64-linux-android", "x86" to "i686-linux-android"),
    "release" to phones,
)

abstract class CargoBuild : DefaultTask() {
    @get:Input abstract val architectures: MapProperty<String, String>
    @get:Internal abstract val repository: DirectoryProperty
    @get:Internal abstract val cargoTarget: DirectoryProperty
    @get:OutputDirectory abstract val libraries: DirectoryProperty
    @get:Inject abstract val exec: ExecOperations
    @get:Inject abstract val files: FileSystemOperations

    init {
        outputs.upToDateWhen { false } // cargo knows better
    }

    @TaskAction
    fun build() {
        val triples = architectures.get()
        exec.exec {
            workingDir(repository)
            environment("CARGO_TARGET_DIR", cargoTarget.get().asFile.path)
            commandLine(
                listOf("scripts/cargo-android.sh", "build", "--locked", "--release") +
                    listOf("--manifest-path", "android/native/Cargo.toml") +
                    triples.values.flatMap { listOf("--target", it) }
            )
        }
        files.sync {
            into(libraries)
            for ((abi, triple) in triples) {
                from(cargoTarget.file("$triple/release/libuxcast.so")) { into(abi) }
            }
        }
    }
}

androidComponents {
    onVariants { variant ->
        val name = variant.name.replaceFirstChar { it.uppercase() }
        val cargo = tasks.register<CargoBuild>("cargoBuild$name") {
            architectures.set(targets.getValue(variant.buildType!!))
            repository.set(rootProject.layout.projectDirectory.dir(".."))
            cargoTarget.set(rootProject.layout.projectDirectory.dir("../target/android"))
        }
        variant.sources.jniLibs?.addGeneratedSourceDirectory(cargo, CargoBuild::libraries)
    }
}
