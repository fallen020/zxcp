// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import android.content.InMemorySharedPreferences
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

class SharedPreferencesEditorTest {
    @Test
    fun `clear keeps puts staged before it`() {
        val preferences = InMemorySharedPreferences()
        preferences.edit().putString("existing", "old").apply()

        preferences
            .edit()
            .putString("staged", "value")
            .clear()
            .apply()

        assertEquals("value", preferences.getString("staged", null))
        assertNull(preferences.getString("existing", null))
    }

    @Test
    fun `flush consumes the pending edits`() {
        val preferences = InMemorySharedPreferences()
        val editor = preferences.edit().putString("key", "first")
        editor.apply()
        preferences.edit().putString("key", "second").apply()

        editor.apply()

        assertEquals("second", preferences.getString("key", null))
    }

    @Test
    fun `putStringSet copies the supplied set`() {
        val preferences = InMemorySharedPreferences()
        val supplied = mutableSetOf("one")
        val editor = preferences.edit().putStringSet("set", supplied)
        supplied.add("mutated")

        editor.apply()

        assertEquals(mutableSetOf("one"), preferences.getStringSet("set", null))
    }
}
