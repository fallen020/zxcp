// SPDX-License-Identifier: GPL-3.0-or-later

import org.gradle.api.tasks.SourceSetContainer
import org.gradle.jvm.tasks.Jar
import org.gradle.kotlin.dsl.getByType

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
    create("probe")
}

configurations["integrationTestImplementation"].extendsFrom(configurations["runtimeClasspath"])

dependencies {
    implementation(project(":api"))
    implementation("org.jetbrains.kotlin:kotlin-stdlib:2.4.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
    implementation("org.jetbrains.kotlinx:kotlinx-serialization-json:1.11.0")
    implementation("org.jetbrains.kotlinx:kotlinx-serialization-json-okio:1.11.0")
    implementation("com.squareup.okhttp3:okhttp:5.5.0")
    implementation("com.squareup.okhttp3:okhttp-zstd:5.5.0")
    implementation("org.jsoup:jsoup:1.23.1")

    testImplementation(kotlin("test"))
    testImplementation("io.reactivex:rxjava:1.3.8")
    "fixtureCompileOnly"(project(":api"))
    "fixtureCompileOnly"("org.jetbrains.kotlin:kotlin-stdlib:2.4.0")
    "fixtureCompileOnly"("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
    "fixtureCompileOnly"("org.jetbrains.kotlinx:kotlinx-serialization-json:1.11.0")

    "probeCompileOnly"(project(":api"))
    "probeCompileOnly"("org.jetbrains.kotlin:kotlin-stdlib:2.4.0")
    "probeCompileOnly"("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
    "probeCompileOnly"("org.jetbrains.kotlinx:kotlinx-serialization-json:1.11.0")
    "probeCompileOnly"("io.reactivex:rxjava:1.3.8")
    "probeCompileOnly"("com.squareup.okhttp3:okhttp:5.5.0")
    "probeCompileOnly"("org.jsoup:jsoup:1.23.1")

    "integrationTestImplementation"(sourceSets.main.get().output)
    "integrationTestImplementation"("org.jetbrains.kotlin:kotlin-test-junit5:2.4.10")
    "integrationTestImplementation"("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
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
        systemProperty(
            "zxcp.probe.dir",
            layout.buildDirectory
                .dir("fixtures")
                .get()
                .asFile.absolutePath,
        )
        shouldRunAfter(tasks.test)
        dependsOn("bridgeJar", "probeHookJar", "probeFactoryJar", "probeParsedJar")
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

val probeHookJar =
    tasks.register<Jar>("probeHookJar") {
        archiveFileName.set("probe-hook.jar")
        destinationDirectory.set(layout.buildDirectory.dir("fixtures"))
        from(sourceSets["probe"].output) { include("probe/**") }
        from("src/probe/AndroidManifest-hook.xml") { rename { "AndroidManifest.xml" } }
        dependsOn(tasks.named("probeClasses"))
    }

val probeParsedJar =
    tasks.register<Jar>("probeParsedJar") {
        archiveFileName.set("probe-parsed.jar")
        destinationDirectory.set(layout.buildDirectory.dir("fixtures"))
        from(sourceSets["probe"].output) { include("probeparsed/**") }
        from("src/probe/AndroidManifest-parsed.xml") { rename { "AndroidManifest.xml" } }
        dependsOn(tasks.named("probeClasses"))
    }

val probeFactoryJar =
    tasks.register<Jar>("probeFactoryJar") {
        archiveFileName.set("probe-factory.jar")
        destinationDirectory.set(layout.buildDirectory.dir("fixtures"))
        from(sourceSets["probe"].output) { include("probefactory/**") }
        from("src/probe/AndroidManifest-factory.xml") { rename { "AndroidManifest.xml" } }
        dependsOn(tasks.named("probeClasses"))
    }
