// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import android.content.Context
import androidx.preference.EditTextPreference
import androidx.preference.ListPreference
import androidx.preference.MultiSelectListPreference
import androidx.preference.Preference
import androidx.preference.SwitchPreferenceCompat
import eu.kanade.tachiyomi.source.model.Filter
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class DispatcherMappingTest {
    @Test
    fun `filter definitions carry kinds values and sort direction`() {
        val sort = Filter.Sort("Order", arrayOf("Latest", "Oldest"), Filter.Sort.Selection(1, false))
        val group = Filter.Group("More", listOf<Filter<*>>(Filter.Text("Author", "Smith")))
        val filters =
            listOf<Filter<*>>(
                Filter.Header("Heading"),
                Filter.Text("Title", "abc"),
                Filter.Select("Genre", arrayOf("All", "Action"), 1),
                Filter.CheckBox("Ongoing", true),
                Filter.TriState("Done", Filter.TriState.STATE_INCLUDE),
                sort,
                group,
            )

        val items = filters.map { filterDefinition(it) }
        val elements = items.associateBy { (it["name"] as JsonPrimitive).content }

        assertEquals("header", (elements["Heading"] as JsonObject)["kind"].toString().trim('"'))
        assertEquals("abc", textOf(elements["Title"] as JsonObject, "value"))
        assertEquals(1, numberOf(elements["Genre"] as JsonObject, "value"))
        assertEquals(listOf("All", "Action"), stringsOf(elements["Genre"] as JsonObject, "values"))
        assertEquals(true, (elements["Ongoing"] as JsonObject)["value"] == JsonPrimitive(true))
        assertEquals(1, numberOf(elements["Done"] as JsonObject, "value"))
        val sortValue = (elements["Order"] as JsonObject)["value"] as JsonObject
        assertEquals(1, numberOf(sortValue, "index"))
        assertEquals(false, (sortValue["ascending"] as JsonPrimitive).content.toBoolean())
        val nested = ((elements["More"] as JsonObject)["filters"] as JsonArray)[0] as JsonObject
        assertEquals("text", textOf(nested, "kind"))
        assertEquals("Smith", textOf(nested, "value"))
    }

    @Test
    fun `select pair values render their display half`() {
        val filter = Filter.Select("Genre", arrayOf(Pair("all", "All"), Pair("action", "Action")), 0)

        val definition = filterDefinition(filter)

        assertEquals(listOf("All", "Action"), stringsOf(definition, "values"))
    }

    @Test
    fun `custom filter kinds map to unsupported instead of failing`() {
        val custom =
            object : Filter<String>("Custom", "") {}

        val definition = filterDefinition(custom)

        assertEquals("unsupported", textOf(definition, "kind"))
        assertEquals("Custom", textOf(definition, "name"))
    }

    @Test
    fun `preference definitions carry kind key and current value`() {
        val toggle = SwitchPreferenceCompat(Context())
        toggle.key = "enabled"
        toggle.title = "Enabled"
        toggle.summary = "Show extra"
        toggle.setChecked(true)
        val text = EditTextPreference(Context())
        text.key = "name"
        text.text = "hello"
        val choice = ListPreference(Context())
        choice.key = "sort"
        choice.entries = arrayOf<CharSequence>("New", "Old")
        choice.entryValues = arrayOf<CharSequence>("new", "old")
        choice.value = "old"

        val toggleJson = preferenceDefinition(toggle)
        assertEquals("switch", textOf(toggleJson, "kind"))
        assertEquals("enabled", textOf(toggleJson, "key"))
        assertEquals(true, (toggleJson["checked"] as JsonPrimitive).content.toBoolean())

        val textJson = preferenceDefinition(text)
        assertEquals("editText", textOf(textJson, "kind"))
        assertEquals("hello", textOf(textJson, "text"))

        val choiceJson = preferenceDefinition(choice)
        assertEquals("old", textOf(choiceJson, "value"))
        assertEquals(listOf("new", "old"), stringsOf(choiceJson, "entryValues"))
    }

    @Test
    fun `string set default serialises as a JSON array and reads back as the same set`() {
        val preference = MultiSelectListPreference(Context())
        preference.key = "tags"
        val defaults = setOf("beta", "alpha")
        preference.defaultValue = defaults

        val definition = preferenceDefinition(preference)

        val default = definition["defaultValue"]
        assertTrue(default is JsonArray, "expected a JSON array but was $default")
        val array = default
        assertEquals("[\"alpha\",\"beta\"]", array.toString())
        assertEquals(defaults, array.map { (it as JsonPrimitive).content }.toSet())
    }

    @Test
    fun `scalar defaults stay JSON primitives`() {
        val text = Preference(Context())
        text.key = "name"
        text.defaultValue = "hello"
        val number = Preference(Context())
        number.key = "count"
        number.defaultValue = 3
        val toggle = Preference(Context())
        toggle.key = "enabled"
        toggle.defaultValue = true

        assertEquals(JsonPrimitive("hello"), preferenceDefinition(text)["defaultValue"])
        assertEquals(JsonPrimitive(3), preferenceDefinition(number)["defaultValue"])
        assertEquals(JsonPrimitive(true), preferenceDefinition(toggle)["defaultValue"])
    }

    private fun textOf(
        value: JsonObject,
        key: String,
    ): String = (value[key] as JsonPrimitive).content

    private fun numberOf(
        value: JsonObject,
        key: String,
    ): Int = (value[key] as JsonPrimitive).content.toInt()

    private fun stringsOf(
        value: JsonObject,
        key: String,
    ): List<String> = (value[key] as JsonArray).map { (it as JsonPrimitive).content }
}
