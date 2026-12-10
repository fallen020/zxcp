// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.source.model.Filter
import eu.kanade.tachiyomi.source.model.FilterList
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertSame

class FilterListBinaryCompatibilityTest {
    @Test
    fun `size and component one expose the published list`() {
        val text = Filter.Text("Author", "")
        val filters = FilterList(listOf(text))

        assertEquals(1, filters.size)
        assertEquals(filters.list, filters.component1())
        assertSame(text, filters.component1()[0])
    }

    @Test
    fun `copy builds a list from a java collection argument`() {
        val filters = FilterList(listOf(Filter.Text("Author", "")))

        val copy = filters.copy(listOf(Filter.CheckBox("Ongoing", false)))

        assertEquals(1, copy.size)
        assertEquals("Ongoing", (copy.list[0] as Filter.CheckBox).name)
    }

    @Test
    fun `copy with no arguments keeps the published filters`() {
        val filters = FilterList(listOf(Filter.Text("Author", "")))

        val copy = filters.copy()

        assertEquals(1, copy.size)
        assertEquals("Author", (copy.list[0] as Filter.Text).name)
    }

    @Test
    fun `published descriptors match the source list api`() {
        val type = FilterList::class.java

        val size = type.getDeclaredMethod("getSize")
        assertEquals(Int::class.javaPrimitiveType, size.returnType)
        assertEquals(0, size.parameterCount)
        assertEquals(List::class.java, type.getDeclaredMethod("component1").returnType)

        val copy = type.getDeclaredMethod("copy", List::class.java)
        assertEquals(type, copy.returnType)
        assertEquals(1, copy.parameterCount)
    }
}
