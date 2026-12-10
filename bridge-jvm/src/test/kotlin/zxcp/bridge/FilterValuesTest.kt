// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.source.model.Filter
import eu.kanade.tachiyomi.source.model.FilterList
import kotlinx.serialization.json.Json
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertTrue

class FilterValuesTest {
    @Test
    fun `applies typed values by filter kind`() {
        val list = handBuiltFilters()
        val values =
            """[
                {"name":"Author","value":"Smith"},
                {"name":"Genre","value":1},
                {"name":"Ongoing","value":true},
                {"name":"Completed","value":2},
                {"name":"Order","value":1},
                {"name":"Nested","value":"deep"}
            ]"""

        applyFilters(list, Json.parseToJsonElement(values))

        assertEquals("Smith", (list[0] as Filter.Text).state)
        assertEquals(1, (list[1] as Filter.Select<*>).state)
        assertEquals(true, (list[2] as Filter.CheckBox).state)
        assertEquals(Filter.TriState.STATE_EXCLUDE, (list[3] as Filter.TriState).state)
        assertEquals(1, (list[4] as Filter.Sort).state.index)
        val group = list[7] as Filter.Group<*>
        assertEquals("deep", (group.filters[0] as Filter.Text).state)
    }

    @Test
    fun `leaves source defaults when no values are supplied`() {
        val list = handBuiltFilters()

        applyFilters(list, Json.parseToJsonElement("[]"))

        assertEquals("", (list[0] as Filter.Text).state)
        assertEquals(0, (list[1] as Filter.Select<*>).state)
        assertEquals(false, (list[2] as Filter.CheckBox).state)
        assertEquals(Filter.TriState.STATE_IGNORE, (list[3] as Filter.TriState).state)
        assertEquals(0, (list[4] as Filter.Sort).state.index)
    }

    @Test
    fun `applies sort direction when supplied`() {
        val list = handBuiltFilters()
        val values = """[{"name":"Order","value":1,"ascending":false}]"""

        applyFilters(list, Json.parseToJsonElement(values))

        assertEquals(Filter.Sort.Selection(1, false), (list[4] as Filter.Sort).state)
    }

    @Test
    fun `rejects sort direction on a non sort filter`() {
        val list = handBuiltFilters()
        val values = """[{"name":"Author","value":"Smith","ascending":false}]"""

        val error =
            assertFailsWith<ExtensionException> {
                applyFilters(list, Json.parseToJsonElement(values))
            }

        assertTrue(error.message.orEmpty().contains("ascending"), error.message)
        assertEquals("", (list[0] as Filter.Text).state)
    }

    @Test
    fun `rejects a filter name the source does not publish`() {
        val list = handBuiltFilters()
        val values = """[{"name":"Missing","value":"x"}]"""

        val error =
            assertFailsWith<ExtensionException> {
                applyFilters(list, Json.parseToJsonElement(values))
            }

        assertTrue(error.message.orEmpty().contains("Missing"), error.message)
    }

    @Test
    fun `rejects a value of the wrong type for a filter kind`() {
        val list = handBuiltFilters()
        val values = """[{"name":"Ongoing","value":"maybe"}]"""

        val error =
            assertFailsWith<ExtensionException> {
                applyFilters(list, Json.parseToJsonElement(values))
            }

        assertTrue(error.message.orEmpty().contains("Ongoing"), error.message)
    }

    @Test
    fun `rejects a select index outside the published values`() {
        val list = handBuiltFilters()
        val values = """[{"name":"Genre","value":99}]"""

        val error =
            assertFailsWith<ExtensionException> {
                applyFilters(list, Json.parseToJsonElement(values))
            }

        assertTrue(error.message.orEmpty().contains("Genre"), error.message)
        assertEquals(0, (list[1] as Filter.Select<*>).state)
    }

    @Test
    fun `rejects a non numeric sort index`() {
        val list = handBuiltFilters()
        val values = """[{"name":"Order","value":"latest"}]"""

        val error =
            assertFailsWith<ExtensionException> {
                applyFilters(list, Json.parseToJsonElement(values))
            }

        assertTrue(error.message.orEmpty().contains("Order"), error.message)
        assertEquals(0, (list[4] as Filter.Sort).state.index)
    }

    @Test
    fun `rejects a value outside the allowed tri state range`() {
        val list = handBuiltFilters()
        val values = """[{"name":"Completed","value":3}]"""

        val error =
            assertFailsWith<ExtensionException> {
                applyFilters(list, Json.parseToJsonElement(values))
            }

        assertTrue(error.message.orEmpty().contains("Completed"), error.message)
    }

    @Test
    fun `rejects a value for a structural filter`() {
        val list = handBuiltFilters()
        val values = """[{"name":"Heading","value":"x"}]"""

        val error =
            assertFailsWith<ExtensionException> {
                applyFilters(list, Json.parseToJsonElement(values))
            }

        assertTrue(error.message.orEmpty().contains("structural"), error.message)
    }

    @Test
    fun `rejects a filter pair without a value`() {
        val list = handBuiltFilters()
        val values = """[{"name":"Author"}]"""

        val error =
            assertFailsWith<ExtensionException> {
                applyFilters(list, Json.parseToJsonElement(values))
            }

        assertTrue(error.message.orEmpty().contains("Author"), error.message)
    }

    @Test
    fun `sort suffix in the value sets the direction`() {
        val list = handBuiltFilters()
        val values = """[{"name":"Order","value":"1:desc"}]"""

        applyFilters(list, Json.parseToJsonElement(values))

        assertEquals(Filter.Sort.Selection(1, false), (list[4] as Filter.Sort).state)
    }

    @Test
    fun `text values keep a trailing asc or desc literally`() {
        val list = handBuiltFilters()
        val values = """[{"name":"Author","value":"Smith:asc"}]"""

        applyFilters(list, Json.parseToJsonElement(values))

        assertEquals("Smith:asc", (list[0] as Filter.Text).state)
    }

    @Test
    fun `duplicate filter names consume values in occurrence order`() {
        val first = Filter.Text("Genre", "")
        val second = Filter.Text("Genre", "")
        val list = FilterList(listOf(first, second))
        val values = """[{"name":"Genre","value":"first"},{"name":"Genre","value":"second"}]"""

        applyFilters(list, Json.parseToJsonElement(values))

        assertEquals("first", first.state)
        assertEquals("second", second.state)
    }

    @Test
    fun `a single supplied value applies only to the first duplicate definition`() {
        val first = Filter.Text("Genre", "")
        val second = Filter.Text("Genre", "")
        val list = FilterList(listOf(first, second))
        val values = """[{"name":"Genre","value":"only"}]"""

        applyFilters(list, Json.parseToJsonElement(values))

        assertEquals("only", first.state)
        assertEquals("", second.state)
    }

    @Test
    fun `unknown filter kinds are skipped unless supplied`() {
        val custom = CustomFilter("Custom")
        val author = Filter.Text("Author", "")
        val list = FilterList(listOf(custom, author))

        applyFilters(list, Json.parseToJsonElement("""[{"name":"Author","value":"Smith"}]"""))
        assertEquals("Smith", author.state)

        val error =
            assertFailsWith<ExtensionException> {
                applyFilters(list, Json.parseToJsonElement("""[{"name":"Custom","value":"x"}]"""))
            }
        assertTrue(error.message.orEmpty().contains("Custom"), error.message)
    }

    private class CustomFilter(
        name: String,
    ) : Filter<String>(name, "")

    private fun handBuiltFilters(): FilterList =
        FilterList(
            listOf(
                Filter.Text("Author", ""),
                Filter.Select("Genre", arrayOf("All", "Action"), 0),
                Filter.CheckBox("Ongoing", false),
                Filter.TriState("Completed", Filter.TriState.STATE_IGNORE),
                Filter.Sort("Order", arrayOf("Latest", "Oldest")),
                Filter.Header("Heading"),
                Filter.Separator(),
                Filter.Group("Group", listOf<Filter<*>>(Filter.Text("Nested", ""))),
            ),
        )
}
