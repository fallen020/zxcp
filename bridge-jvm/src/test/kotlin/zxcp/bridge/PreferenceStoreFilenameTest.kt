// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import android.content.Context
import android.content.InMemorySharedPreferences
import android.preference.PreferenceManager
import java.io.File
import java.nio.file.Files
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class PreferenceStoreFilenameTest {
    @Test
    fun `store names differing only in an unpaired surrogate keep separate files`() {
        val directory = Files.createTempDirectory("zxcp-data-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            val prefix = "a".repeat(210)
            val stores =
                listOf(
                    prefix + "\uD800" to "high-one",
                    prefix + "\uD801" to "high-two",
                    prefix + "?" to "question",
                )
            for ((name, marker) in stores) {
                PreferenceManager
                    .getSharedPreferences(Context(), name)
                    .edit()
                    .putString("v", marker)
                    .apply()
            }

            val properties =
                File(directory, "preferences")
                    .walkTopDown()
                    .filter { it.isFile && it.name.endsWith(".properties") }
                    .toList()
            assertEquals(stores.size, properties.size, "expected one store file per name, got $properties")
            val markers = properties.map { InMemorySharedPreferences(it).getString("v", null) }.toSet()
            assertEquals(stores.map { it.second }.toSet(), markers)
        } finally {
            if (previous == null) {
                System.clearProperty("zxcp.dataDir")
            } else {
                System.setProperty("zxcp.dataDir", previous)
            }
            directory.deleteRecursively()
        }
    }

    @Test
    fun `store names at and over the file budget keep distinct files`() {
        val directory = Files.createTempDirectory("zxcp-data-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            val atBudget = "a".repeat(203)
            val overBudget = "a".repeat(204)
            PreferenceManager
                .getSharedPreferences(Context(), atBudget)
                .edit()
                .putString("v", "at-budget")
                .apply()
            PreferenceManager
                .getSharedPreferences(Context(), overBudget)
                .edit()
                .putString("v", "over-budget")
                .apply()

            val properties =
                File(directory, "preferences")
                    .walkTopDown()
                    .filter { it.isFile && it.name.endsWith(".properties") }
                    .toList()
            assertEquals(2, properties.size, "expected two store files, got $properties")
            val stems = properties.map { it.name.removeSuffix(".properties") }
            assertTrue(atBudget in stems, "at-budget name must keep its verbatim file name, got $stems")
            val overStem = stems.single { it != atBudget }
            assertTrue("~h" in overStem, "over-budget name must use the digest form, got $overStem")
            assertEquals(203, overStem.toByteArray(Charsets.UTF_8).size)
            val markers = properties.map { InMemorySharedPreferences(it).getString("v", null) }.toSet()
            assertEquals(setOf("at-budget", "over-budget"), markers)
        } finally {
            if (previous == null) {
                System.clearProperty("zxcp.dataDir")
            } else {
                System.setProperty("zxcp.dataDir", previous)
            }
            directory.deleteRecursively()
        }
    }

    @Test
    fun `long namespace directory components stay within the component limit`() {
        val directory = Files.createTempDirectory("zxcp-data-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            PreferenceManager.withNamespace("n".repeat(300)) {
                PreferenceManager
                    .getDefaultSharedPreferences(Context())
                    .edit()
                    .putString("v", "dir-probe")
                    .apply()
            }

            val root = File(directory, "preferences")
            val files = root.walkTopDown().filter { it.isFile }.toList()
            assertTrue(files.isNotEmpty(), "expected store files under ${root.path}")
            for (file in files) {
                for (component in root.toPath().relativize(file.toPath())) {
                    assertTrue(
                        component.toString().toByteArray(Charsets.UTF_8).size <= 255,
                        "component exceeds 255 bytes: $component",
                    )
                }
            }
            val properties = files.filter { it.name.endsWith(".properties") }
            assertEquals(1, properties.size, "expected one store file, got $properties")
            assertEquals("dir-probe", InMemorySharedPreferences(properties.single()).getString("v", null))
        } finally {
            if (previous == null) {
                System.clearProperty("zxcp.dataDir")
            } else {
                System.setProperty("zxcp.dataDir", previous)
            }
            directory.deleteRecursively()
        }
    }

    @Test
    fun `literal digest marker name does not collide with a digest form`() {
        val directory = Files.createTempDirectory("zxcp-data-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            PreferenceManager
                .getSharedPreferences(Context(), "b".repeat(300))
                .edit()
                .putString("v", "long")
                .apply()
            val root = File(directory, "preferences")
            val first =
                root
                    .walkTopDown()
                    .filter { it.isFile && it.name.endsWith(".properties") }
                    .single()
            val stem = first.name.removeSuffix(".properties")
            assertTrue("~h" in stem, "expected a digest form to copy literally, got $stem")

            PreferenceManager
                .getSharedPreferences(Context(), stem)
                .edit()
                .putString("v", "literal")
                .apply()

            val properties =
                root
                    .walkTopDown()
                    .filter { it.isFile && it.name.endsWith(".properties") }
                    .toList()
            assertEquals(2, properties.size, "expected two store files, got $properties")
            val markers = properties.map { InMemorySharedPreferences(it).getString("v", null) }.toSet()
            assertEquals(setOf("long", "literal"), markers)
        } finally {
            if (previous == null) {
                System.clearProperty("zxcp.dataDir")
            } else {
                System.setProperty("zxcp.dataDir", previous)
            }
            directory.deleteRecursively()
        }
    }
}
