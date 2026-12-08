import org.gradle.api.artifacts.type.ArtifactTypeDefinition
import org.gradle.api.tasks.SourceSetContainer
import org.gradle.jvm.tasks.Jar
import org.gradle.kotlin.dsl.getByType
import java.util.zip.ZipFile

plugins {
    kotlin("jvm") version "2.4.10"
    kotlin("plugin.serialization") version "2.4.10"
    application
    id("org.jlleitschuh.gradle.ktlint") version "13.1.0"
    id("io.gitlab.arturbosch.detekt") version "1.23.8"
}

group = "zxcp"
version = "0.1.0"

sourceSets {
    create("fixture")
    create("integrationTest")
}

configurations["integrationTestImplementation"].extendsFrom(configurations["runtimeClasspath"])

// The compile-only source API is published as an AAR. Resolve that artifact explicitly and copy
// its classes.jar into a plain jar so a JVM-only project can put the API on the fixture classpath.
val sourceApi by configurations.creating {
    isCanBeConsumed = false
    isCanBeResolved = true
    attributes.attribute(ArtifactTypeDefinition.ARTIFACT_TYPE_ATTRIBUTE, "aar")
}

val extractedApi = layout.buildDirectory.file("source-api/classes.jar")

val extractSourceApi =
    tasks.register("extractSourceApi") {
        description = "Extracts the compile-only source API classes from its published AAR."
        group = "build"
        inputs.files(sourceApi)
        outputs.file(extractedApi)
        doLast {
            val archive =
                sourceApi.files.firstOrNull { it.name.endsWith(".aar") }
                    ?: error("source API artifact was not published as an AAR")
            val destination = extractedApi.get().asFile
            destination.parentFile.mkdirs()
            ZipFile(archive).use { zip ->
                val entry =
                    zip.getEntry("classes.jar")
                        ?: error("source API archive has no classes.jar: ${archive.name}")
                zip.getInputStream(entry).use { input ->
                    destination.outputStream().use { output -> input.copyTo(output) }
                }
            }
        }
    }

dependencies {
    implementation(project(":api"))
    implementation("org.jetbrains.kotlin:kotlin-stdlib:2.4.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
    implementation("org.jetbrains.kotlinx:kotlinx-serialization-json:1.11.0")
    implementation("org.jetbrains.kotlinx:kotlinx-serialization-json-okio:1.11.0")
    implementation("com.squareup.okhttp3:okhttp:5.5.0")
    implementation("com.squareup.okhttp3:okhttp-zstd:5.5.0")
    implementation("org.jsoup:jsoup:1.23.1")
    implementation("com.github.mihonapp:injekt:91edab2317")

    testImplementation(kotlin("test"))
    sourceApi("com.github.mihonapp:tachiyomix:1.6.0@aar")
    "fixtureCompileOnly"(files(extractedApi))
    "fixtureCompileOnly"(project(":standins"))
    "fixtureCompileOnly"("org.jetbrains.kotlin:kotlin-stdlib:2.4.0")
    "fixtureCompileOnly"("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
    "fixtureCompileOnly"("org.jetbrains.kotlinx:kotlinx-serialization-json:1.11.0")

    "integrationTestImplementation"(sourceSets.main.get().output)
    "integrationTestImplementation"("org.jetbrains.kotlin:kotlin-test-junit5:2.4.10")
    "integrationTestImplementation"("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
}

tasks.named("compileFixtureKotlin") {
    dependsOn(extractSourceApi)
}

kotlin {
    jvmToolchain(21)
}

application {
    mainClass.set("zxcp.bridge.MainKt")
}

subprojects {
    apply(plugin = "org.jlleitschuh.gradle.ktlint")
    apply(plugin = "io.gitlab.arturbosch.detekt")
}

ktlint {
    version.set("1.8.0")
}

detekt {
    config.setFrom(file("config/detekt/detekt.yml"))
    buildUponDefaultConfig = true
}

val integrationTestTask =
    tasks.register<Test>("integrationTest") {
        description = "Runs the JVM integration test against the signed fixture extension."
        group = "verification"
        testClassesDirs = sourceSets["integrationTest"].output.classesDirs
        classpath = sourceSets["integrationTest"].runtimeClasspath
        systemProperty(
            "zxcp.fixture.dir",
            layout.projectDirectory
                .dir("fixtures")
                .asFile.absolutePath,
        )
        shouldRunAfter(tasks.test)
        dependsOn("bridgeJar")
        useJUnitPlatform()
    }

tasks.named<Test>("test") {
    useJUnitPlatform()
    systemProperty(
        "zxcp.fixture.dir",
        layout.projectDirectory
            .dir("fixtures")
            .asFile.absolutePath,
    )
}

tasks.named("check") {
    dependsOn(integrationTestTask)
}

val bridgeJar =
    tasks.register<Jar>("bridgeJar") {
        archiveFileName.set("bridge.jar")
        destinationDirectory.set(layout.buildDirectory.dir("libs"))
        manifest {
            attributes["Main-Class"] = "zxcp.bridge.MainKt"
        }
        duplicatesStrategy = DuplicatesStrategy.EXCLUDE
        from(sourceSets.main.get().output)
        from({
            val apiClasses =
                project(":api")
                    .extensions
                    .getByType<SourceSetContainer>()
                    .main
                    .get()
                    .output.files
            val libraries =
                configurations.runtimeClasspath.get().map {
                    if (it.isDirectory) it else zipTree(it)
                }
            apiClasses + libraries
        })
        dependsOn(":api:jar", ":standins:jar")
    }

tasks.named("build") {
    dependsOn(bridgeJar)
}

val fixtureJar =
    tasks.register<Jar>("fixtureJar") {
        archiveFileName.set("fixture-unsigned.jar")
        destinationDirectory.set(layout.buildDirectory.dir("fixtures"))
        from(sourceSets["fixture"].output)
        from("src/fixture/AndroidManifest.xml")
        dependsOn(tasks.named("fixtureClasses"))
    }
