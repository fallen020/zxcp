// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import uy.kohesive.injekt.Injekt
import uy.kohesive.injekt.api.FullTypeReference
import uy.kohesive.injekt.api.InjektFactory
import uy.kohesive.injekt.api.InjektScope
import java.lang.reflect.Type
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertSame
import kotlin.test.assertTrue

class InjektStandinTest {
    @Test
    fun `shared registry is usable as the factory interface`() {
        val factory = Injekt as InjektFactory

        assertSame(Injekt, factory)
    }

    @Test
    fun `factory lookup returns the registered singleton by type`() {
        val scope = InjektScope()
        scope.addSingleton(object : FullTypeReference<String>() {}, "registered")
        val factory = scope as InjektFactory

        val found: String = factory.getInstance(object : FullTypeReference<String>() {}.type)

        assertEquals("registered", found)
    }

    @Test
    fun `factory interface carries the published getInstance descriptor`() {
        val method = InjektFactory::class.java.getMethod("getInstance", Type::class.java)

        assertTrue(InjektFactory::class.java.isInterface)
        assertEquals(Any::class.java, method.returnType)
    }
}
