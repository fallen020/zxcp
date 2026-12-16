// SPDX-License-Identifier: GPL-3.0-or-later

plugins {
    kotlin("jvm") version "2.4.10"
    `java-library`
}

group = "zxcp"
version = "0.1.0"

dependencies {
    api(project(":standins"))
    implementation("org.jetbrains.kotlin:kotlin-stdlib:2.4.10")
    implementation("org.jetbrains.kotlinx:kotlinx-serialization-json:1.11.0")
    implementation("com.squareup.okhttp3:okhttp:5.5.0")
    implementation("com.squareup.okhttp3:okhttp-brotli:5.5.0")
    // RxJava 1: the published fetch descriptors return rx.Observable, so the bridge must link it.
    implementation("io.reactivex:rxjava:1.3.8")
    implementation("org.jsoup:jsoup:1.23.1")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
}

kotlin {
    jvmToolchain(21)
}
