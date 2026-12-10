// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertTrue

class JsonParamsTest {
    private fun params(body: String): JsonObject = Json.parseToJsonElement(body) as JsonObject

    @Test
    fun `requiredInt reads an integer`() {
        assertEquals(3, JsonParams.requiredInt(params("""{"page":3}"""), "page"))
    }

    @Test
    fun `requiredInt rejects a missing value`() {
        val error =
            assertFailsWith<ExtensionException> {
                JsonParams.requiredInt(params("""{}"""), "page")
            }

        assertTrue(error.message.orEmpty().contains("page is required"), error.message)
    }

    @Test
    fun `requiredInt rejects a string value`() {
        val error =
            assertFailsWith<ExtensionException> {
                JsonParams.requiredInt(params("""{"page":"1"}"""), "page")
            }

        assertTrue(error.message.orEmpty().contains("page must be an integer"), error.message)
    }

    @Test
    fun `requiredInt rejects a float value`() {
        val error =
            assertFailsWith<ExtensionException> {
                JsonParams.requiredInt(params("""{"page":1.5}"""), "page")
            }

        assertTrue(error.message.orEmpty().contains("page must be an integer"), error.message)
    }

    @Test
    fun `requiredString rejects a numeric value`() {
        val error =
            assertFailsWith<ExtensionException> {
                JsonParams.requiredString(params("""{"query":7}"""), "query")
            }

        assertTrue(error.message.orEmpty().contains("query must be a string"), error.message)
    }

    @Test
    fun `required distinguishes a wrong type from a missing value`() {
        val missing =
            assertFailsWith<ExtensionException> {
                JsonParams.required(params("""{}"""), "url")
            }
        val wrongType =
            assertFailsWith<ExtensionException> {
                JsonParams.required(params("""{"url":7}"""), "url")
            }

        assertTrue(missing.message.orEmpty().contains("url is required"), missing.message)
        assertTrue(wrongType.message.orEmpty().contains("url must be a string"), wrongType.message)
    }
}
