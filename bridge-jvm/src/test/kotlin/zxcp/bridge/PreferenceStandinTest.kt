// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import android.content.Context
import android.content.InMemorySharedPreferences
import android.preference.PreferenceManager
import androidx.preference.CheckBoxPreference
import androidx.preference.EditTextPreference
import androidx.preference.ListPreference
import androidx.preference.MultiSelectListPreference
import androidx.preference.Preference
import androidx.preference.PreferenceScreen
import androidx.preference.SwitchPreferenceCompat
import java.io.File
import java.nio.file.Files
import java.nio.file.attribute.PosixFilePermissions
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertSame
import kotlin.test.assertTrue

class PreferenceStandinTest {
    @Test
    fun `file backed preferences survive a new instance`() {
        val directory = Files.createTempDirectory("zxcp-prefs-").toFile()
        try {
            val file = File(directory, "store.properties")
            val first = InMemorySharedPreferences(file)
            first
                .edit()
                .putString("name", "value")
                .putInt("count", 3)
                .putLong("stamp", 42L)
                .putFloat("ratio", 1.5f)
                .putBoolean("enabled", true)
                .putStringSet("tags", mutableSetOf("one", "two"))
                .apply()

            val second = InMemorySharedPreferences(file)

            assertEquals("value", second.getString("name", null))
            assertEquals(3, second.getInt("count", 0))
            assertEquals(42L, second.getLong("stamp", 0L))
            assertEquals(1.5f, second.getFloat("ratio", 0f))
            assertEquals(true, second.getBoolean("enabled", false))
            assertEquals(mutableSetOf("one", "two"), second.getStringSet("tags", null))
        } finally {
            directory.deleteRecursively()
        }
    }

    @Test
    fun `file backed preferences persist removals and clears`() {
        val directory = Files.createTempDirectory("zxcp-prefs-").toFile()
        try {
            val file = File(directory, "store.properties")
            val first = InMemorySharedPreferences(file)
            first
                .edit()
                .putString("keep", "yes")
                .putString("drop", "yes")
                .apply()
            first.edit().remove("drop").apply()

            val second = InMemorySharedPreferences(file)
            assertEquals("yes", second.getString("keep", null))
            assertNull(second.getString("drop", null))

            second.edit().clear().apply()
            assertNull(InMemorySharedPreferences(file).getString("keep", null))
        } finally {
            directory.deleteRecursively()
        }
    }

    @Test
    fun `commit returns false when the backing file cannot be parsed`() {
        val directory = Files.createTempDirectory("zxcp-prefs-").toFile()
        try {
            val file = File(directory, "store.properties")
            val preferences = InMemorySharedPreferences(file)
            file.writeText("key=\\uZZZZ\n")

            assertFalse(preferences.edit().putString("name", "value").commit())
            assertNull(preferences.getString("name", null))
        } finally {
            directory.deleteRecursively()
        }
    }

    @Test
    fun `commit returns true when the backing file parses`() {
        val directory = Files.createTempDirectory("zxcp-prefs-").toFile()
        try {
            val file = File(directory, "store.properties")
            val preferences = InMemorySharedPreferences(file)
            file.writeText("key=S:old\n")

            assertTrue(preferences.edit().putString("name", "value").commit())
        } finally {
            directory.deleteRecursively()
        }
    }

    @Test
    fun `preference manager stores files under the data directory`() {
        val directory = Files.createTempDirectory("zxcp-data-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            val namespace = "pkg-" + directory.name
            PreferenceManager.withNamespace(namespace) {
                val preferences = PreferenceManager.getDefaultSharedPreferences(Context())
                preferences.edit().putBoolean("probe_enabled", true).apply()
            }

            val stored = File(directory, "preferences/$namespace/zxcp_preferences.properties")
            assertTrue(stored.isFile, "expected preference file at ${stored.path}")
            val reloaded = InMemorySharedPreferences(stored)
            assertTrue(reloaded.getBoolean("probe_enabled", false))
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
    fun `two store instances keep disjoint keys written after both loaded`() {
        val directory = Files.createTempDirectory("zxcp-prefs-").toFile()
        try {
            val file = File(directory, "store.properties")
            val first = InMemorySharedPreferences(file)
            val second = InMemorySharedPreferences(file)
            first.edit().putString("from_first", "one").apply()
            second.edit().putString("from_second", "two").apply()

            val reloaded = InMemorySharedPreferences(file)
            assertEquals("one", reloaded.getString("from_first", null))
            assertEquals("two", reloaded.getString("from_second", null))
        } finally {
            directory.deleteRecursively()
        }
    }

    @Test
    fun `cached reads refresh after another instance writes the store`() {
        val directory = Files.createTempDirectory("zxcp-prefs-").toFile()
        try {
            val file = File(directory, "store.properties")
            val first = InMemorySharedPreferences(file)
            first
                .edit()
                .putString("name", "first")
                .putInt("count", 1)
                .apply()
            assertEquals("first", first.getString("name", null))

            val second = InMemorySharedPreferences(file)
            second.edit().putString("name", "second-value").apply()

            assertEquals("second-value", first.getString("name", null))
            assertEquals(1, first.getInt("count", 0))

            second
                .edit()
                .remove("name")
                .putString("other", "present")
                .apply()

            assertFalse(first.contains("name"))
            assertEquals("present", first.getString("other", null))

            first.edit().putString("name", "third").apply()
            assertEquals("third", first.getString("name", null))
        } finally {
            directory.deleteRecursively()
        }
    }

    @Test
    fun `cached reads serve last-good values after a malformed external replacement and retry when fixed`() {
        val directory = Files.createTempDirectory("zxcp-prefs-").toFile()
        try {
            val file = File(directory, "store.properties")
            val preferences = InMemorySharedPreferences(file)
            preferences.edit().putString("name", "first").apply()

            file.writeText("name=X:bad\n")
            assertEquals("first", preferences.getString("name", null))
            assertEquals("first", preferences.getString("name", null))
            assertFalse(preferences.edit().putString("name", "second").commit())
            assertEquals("first", preferences.getString("name", null))

            file.writeText("name=S:fixed-value\n")
            assertEquals("fixed-value", preferences.getString("name", null))
        } finally {
            directory.deleteRecursively()
        }
    }

    @Test
    fun `threads spawned inside a namespace inherit it`() {
        val directory = Files.createTempDirectory("zxcp-data-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            val namespace = "pkg-thread-" + directory.name
            PreferenceManager.withNamespace(namespace) {
                val worker =
                    Thread {
                        PreferenceManager
                            .getDefaultSharedPreferences(Context())
                            .edit()
                            .putString("spawned", "yes")
                            .apply()
                    }
                worker.start()
                worker.join()
            }

            val namespaced = File(directory, "preferences/$namespace/zxcp_preferences.properties")
            assertTrue(namespaced.isFile, "expected namespaced store at ${namespaced.path}")
            assertEquals("yes", InMemorySharedPreferences(namespaced).getString("spawned", null))
            val global = File(directory, "preferences/zxcp_preferences.properties")
            assertFalse(global.exists(), "spawned thread must not write the global store")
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
    fun `store names that sanitize alike keep separate files`() {
        val directory = Files.createTempDirectory("zxcp-data-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            val namespace = "pkg-names-" + directory.name
            PreferenceManager.withNamespace(namespace) {
                PreferenceManager
                    .getSharedPreferences(Context(), "my prefs")
                    .edit()
                    .putString("v", "spaced")
                    .apply()
                PreferenceManager
                    .getSharedPreferences(Context(), "my_prefs")
                    .edit()
                    .putString("v", "plain")
                    .apply()
            }

            val files =
                File(directory, "preferences/$namespace")
                    .listFiles()
                    ?.filter { it.name.endsWith(".properties") }
            assertEquals(2, files?.size, "expected two store files, got $files")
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
    fun `store names with dot segments stay inside the preferences root`() {
        val directory = Files.createTempDirectory("zxcp-data-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            File(directory, "preferences").mkdirs()
            File(directory, "preferences/a").mkdirs()
            val tag = directory.name
            val crafted =
                listOf(
                    "../escape-$tag",
                    "a/../../b-$tag",
                    "..",
                    ".",
                    "/abs-$tag",
                    "C:\\escape-$tag",
                    "..\\escape-$tag",
                )
            for (name in crafted) {
                PreferenceManager
                    .getSharedPreferences(Context(), name)
                    .edit()
                    .putString("v", name)
                    .apply()
            }
            PreferenceManager
                .getSharedPreferences(Context(), "plain-store-$tag")
                .edit()
                .putString("v", "plain")
                .apply()

            val root = File(directory, "preferences")
            val rootPath = root.canonicalFile.toPath()
            val escaped =
                directory
                    .walkTopDown()
                    .filter { it.isFile }
                    .filter { it.name.endsWith(".properties") || it.name.endsWith(".lock") }
                    .map { it.canonicalFile }
                    .filter { !it.toPath().startsWith(rootPath) }
                    .toList()
            assertTrue(escaped.isEmpty(), "store files escaped the preferences root: $escaped")
            val plain = File(root, "plain-store-$tag.properties")
            assertTrue(plain.isFile, "plain store must keep its file name under ${root.path}")
            assertEquals("plain", InMemorySharedPreferences(plain).getString("v", null))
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
    fun `spaced store name does not share a file with its literal digest name`() {
        val directory = Files.createTempDirectory("zxcp-data-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            val namespace = "pkg-collision-" + directory.name
            PreferenceManager.withNamespace(namespace) {
                PreferenceManager
                    .getSharedPreferences(Context(), "my prefs")
                    .edit()
                    .putString("v", "spaced")
                    .apply()
                PreferenceManager
                    .getSharedPreferences(Context(), "my_prefs-a473b1df")
                    .edit()
                    .putString("v", "literal")
                    .apply()
            }

            val literal = File(directory, "preferences/$namespace/my_prefs-a473b1df.properties")
            assertTrue(literal.isFile, "expected literal store file at ${literal.path}")
            assertEquals("literal", InMemorySharedPreferences(literal).getString("v", null))

            val files =
                File(directory, "preferences/$namespace")
                    .listFiles()
                    ?.filter { it.name.endsWith(".properties") }
            assertEquals(2, files?.size, "expected two store files, got $files")
            val spaced = files.orEmpty().single { it.absolutePath != literal.absolutePath }
            assertEquals("spaced", InMemorySharedPreferences(spaced).getString("v", null))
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
    fun `plain store names keep their current file name`() {
        val directory = Files.createTempDirectory("zxcp-data-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            val namespace = "pkg-plain-" + directory.name
            PreferenceManager.withNamespace(namespace) {
                PreferenceManager
                    .getSharedPreferences(Context(), "my_prefs")
                    .edit()
                    .putString("v", "plain")
                    .apply()
                PreferenceManager
                    .getDefaultSharedPreferences(Context())
                    .edit()
                    .putString("v", "default")
                    .apply()
            }

            val plain = File(directory, "preferences/$namespace/my_prefs.properties")
            assertTrue(plain.isFile, "expected plain store file at ${plain.path}")
            assertEquals("plain", InMemorySharedPreferences(plain).getString("v", null))
            val default = File(directory, "preferences/$namespace/zxcp_preferences.properties")
            assertTrue(default.isFile, "expected default store file at ${default.path}")
            assertEquals("default", InMemorySharedPreferences(default).getString("v", null))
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
    fun `maximally encoded and long store names stay within the component limit and keep separate files`() {
        val directory = Files.createTempDirectory("zxcp-data-").toFile()
        val previous = System.getProperty("zxcp.dataDir")
        try {
            System.setProperty("zxcp.dataDir", directory.absolutePath)
            val stores =
                listOf(
                    "a ".repeat(50) to "encoded",
                    "a ".repeat(50) + "x" to "encoded-tail",
                    "a".repeat(300) to "plain-long",
                    "界".repeat(100) to "wide-long",
                )
            for ((name, marker) in stores) {
                PreferenceManager
                    .getSharedPreferences(Context(), name)
                    .edit()
                    .putString("v", marker)
                    .apply()
            }

            val root = File(directory, "preferences")
            val files = root.walkTopDown().filter { it.isFile }.toList()
            assertTrue(files.isNotEmpty(), "expected store files under ${root.path}")
            for (file in files) {
                assertTrue(
                    file.name.toByteArray(Charsets.UTF_8).size <= 255,
                    "component exceeds 255 bytes: ${file.name}",
                )
            }
            val properties = files.filter { it.name.endsWith(".properties") }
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
    fun `preference files are created private and rewrites keep them private`() {
        val directory = Files.createTempDirectory("zxcp-prefs-").toFile()
        try {
            val supportsPosix =
                directory
                    .toPath()
                    .fileSystem
                    .supportedFileAttributeViews()
                    .contains("posix")
            if (!supportsPosix) {
                return
            }
            val privatePermissions = PosixFilePermissions.fromString("rw-------")
            val file = File(directory, "store.properties")
            val preferences = InMemorySharedPreferences(file)
            preferences.edit().putString("name", "value").apply()

            // The temp file is moved into place, so its mode becomes the file's mode.
            assertEquals(privatePermissions, Files.getPosixFilePermissions(file.toPath()))

            Files.setPosixFilePermissions(file.toPath(), privatePermissions)
            preferences.edit().putString("name", "other").apply()

            assertEquals(privatePermissions, Files.getPosixFilePermissions(file.toPath()))
            assertEquals("other", InMemorySharedPreferences(file).getString("name", null))
        } finally {
            directory.deleteRecursively()
        }
    }

    @Test
    fun `typed getters fail on a stored value of another type`() {
        val preferences = InMemorySharedPreferences()
        preferences.edit().putInt("count", 3).apply()

        kotlin.test.assertFailsWith<ClassCastException> { preferences.getString("count", null) }
    }

    @Test
    fun `preference screen records added preferences`() {
        val screen = PreferenceScreen()
        val toggle = SwitchPreferenceCompat(Context())
        toggle.key = "enabled"
        toggle.title = "Enabled"
        toggle.setChecked(true)
        val text = EditTextPreference(Context())
        text.key = "name"
        text.text = "hello"
        val choice = ListPreference(Context())
        choice.key = "sort"
        choice.entries = arrayOf<CharSequence>("New", "Old")
        choice.entryValues = arrayOf<CharSequence>("new", "old")
        choice.setValueIndex(1)

        assertTrue(screen.addPreference(toggle))
        assertTrue(screen.addPreference(text))
        assertTrue(screen.addPreference(choice))

        assertEquals(listOf(toggle, text, choice), screen.preferences)
        assertTrue(toggle.isChecked())
        assertEquals("hello", text.text)
        assertEquals("old", choice.value)
        assertEquals(1, choice.findIndexOfValue("old"))
    }

    @Test
    fun `preference screen inherits preference operations`() {
        val context = Context()
        val screen = PreferenceScreen(context)

        screen.isEnabled = false
        screen.key = "settings"
        screen.title = "Settings"

        assertFalse(screen.isEnabled)
        assertEquals("settings", screen.key)
        assertEquals("Settings", screen.title)
        assertEquals(context, screen.context)
        val asPreference: Preference = screen
        asPreference.isVisible = false
        assertFalse(screen.isVisible)
    }

    @Test
    fun `edit text preference keeps the supplied context`() {
        val context = Context()

        val preference = EditTextPreference(context)

        assertSame(context, preference.context)
        assertFalse(Preference().context === context)
    }

    @Test
    fun `setChecked applies without consulting the change listener`() {
        val toggle = CheckBoxPreference(Context())
        var calls = 0
        toggle.onPreferenceChangeListener =
            object : Preference.OnPreferenceChangeListener {
                override fun onPreferenceChange(
                    preference: Preference,
                    newValue: Any?,
                ): Boolean {
                    calls++
                    return false
                }
            }

        toggle.setChecked(true)
        assertTrue(toggle.isChecked())

        toggle.setChecked(false)
        assertFalse(toggle.isChecked())

        assertEquals(0, calls)
    }

    @Test
    fun `multi select preference exposes its values`() {
        val preference = MultiSelectListPreference(Context())
        preference.entries = arrayOf<CharSequence>("One", "Two")
        preference.entryValues = arrayOf<CharSequence>("one", "two")

        preference.values = mutableSetOf("two")

        assertEquals(mutableSetOf("two"), preference.values)
        assertEquals(1, preference.findIndexOfValue("two"))
    }

    @Test
    fun `multi select preference keeps the supplied context`() {
        val context = Context()

        val preference = MultiSelectListPreference(context)

        assertSame(context, preference.context)
        assertFalse(Preference().context === context)
    }

    @Test
    fun `list preference returns -1 for a null lookup`() {
        val choice = ListPreference(Context())
        choice.entries = arrayOf<CharSequence>("New", "Old")
        choice.entryValues = arrayOf<CharSequence>("new", "old")

        assertEquals(-1, choice.findIndexOfValue(null))
        assertEquals(1, choice.findIndexOfValue("old"))
        assertEquals(-1, choice.findIndexOfValue("missing"))
    }

    @Test
    fun `list and multi select setters apply despite a rejecting listener`() {
        val rejecting =
            object : Preference.OnPreferenceChangeListener {
                override fun onPreferenceChange(
                    preference: Preference,
                    newValue: Any?,
                ): Boolean = false
            }
        val choice = ListPreference(Context())
        choice.entries = arrayOf<CharSequence>("New", "Old")
        choice.entryValues = arrayOf<CharSequence>("new", "old")
        choice.onPreferenceChangeListener = rejecting
        choice.value = "old"

        val multi = MultiSelectListPreference(Context())
        multi.onPreferenceChangeListener = rejecting
        multi.values = mutableSetOf("one")

        assertEquals("old", choice.value)
        assertEquals(mutableSetOf("one"), multi.values)
    }

    @Test
    fun `programmatic text assignment applies without consulting the change listener`() {
        val text = EditTextPreference(Context())
        var calls = 0
        text.onPreferenceChangeListener =
            object : Preference.OnPreferenceChangeListener {
                override fun onPreferenceChange(
                    preference: Preference,
                    newValue: Any?,
                ): Boolean {
                    calls++
                    return false
                }
            }

        text.text = "hello"
        assertEquals("hello", text.text)

        text.text = null
        assertNull(text.text)

        text.text = ""
        assertEquals("", text.text)

        assertEquals(0, calls)
    }

    @Test
    fun `setting value index without entry values keeps the current value`() {
        val choice = ListPreference(Context())
        choice.value = "old"
        choice.entryValues = null

        choice.setValueIndex(1)

        assertEquals("old", choice.value)
    }

    @Test
    fun `setting value index with entry values sets the indexed value`() {
        val choice = ListPreference(Context())
        choice.entryValues = arrayOf<CharSequence>("new", "old")

        choice.setValueIndex(1)

        assertEquals("old", choice.value)
    }

    @Test
    fun `private mode constant matches the platform value`() {
        assertEquals(0, Context.MODE_PRIVATE)
    }
}
