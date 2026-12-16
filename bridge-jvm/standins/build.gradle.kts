// SPDX-License-Identifier: GPL-3.0-or-later

plugins {
    kotlin("jvm") version "2.4.10"
    `java-library`
}

group = "zxcp"
version = "0.1.0"

dependencies {
    api("org.jetbrains.kotlin:kotlin-stdlib:2.4.10")
}

kotlin {
    jvmToolchain(21)
}
