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
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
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
    fun `two state preferences consult change listeners`() {
        val toggle = CheckBoxPreference(Context())
        var seen: Any? = null
        toggle.onPreferenceChangeListener =
            object : Preference.OnPreferenceChangeListener {
                override fun onPreferenceChange(
                    preference: Preference,
                    newValue: Any?,
                ): Boolean {
                    seen = newValue
                    return newValue == true
                }
            }

        toggle.setChecked(true)
        toggle.setChecked(false)

        assertEquals(false, seen)
        assertTrue(toggle.isChecked())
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
    fun `private mode constant matches the platform value`() {
        assertEquals(0, Context.MODE_PRIVATE)
    }
}
