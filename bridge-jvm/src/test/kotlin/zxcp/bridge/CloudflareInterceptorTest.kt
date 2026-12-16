// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import eu.kanade.tachiyomi.network.interceptor.CloudflareInterceptor
import okhttp3.Interceptor
import okhttp3.MediaType
import okhttp3.OkHttpClient
import okhttp3.Protocol
import okhttp3.Request
import okhttp3.Response
import okhttp3.ResponseBody
import okio.Buffer
import okio.BufferedSource
import okio.buffer
import java.io.IOException
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertTrue

class CloudflareInterceptorTest {
    private class TrackingBody(
        private val bytes: ByteArray,
    ) : ResponseBody() {
        var closed = false

        override fun contentType(): MediaType? = null

        override fun contentLength(): Long = bytes.size.toLong()

        override fun source(): BufferedSource {
            val buffer = Buffer()
            buffer.write(bytes)
            return buffer
        }

        override fun close() {
            closed = true
        }
    }

    @Test
    fun `a challenge response is closed before the failure is thrown`() {
        val body = TrackingBody("challenge-platform".toByteArray())
        val challenge =
            Interceptor { chain ->
                Response
                    .Builder()
                    .request(chain.request())
                    .protocol(Protocol.HTTP_1_1)
                    .code(403)
                    .message("Forbidden")
                    .header("cf-mitigated", "challenge")
                    .body(body)
                    .build()
            }
        val client =
            OkHttpClient
                .Builder()
                .addInterceptor(CloudflareInterceptor())
                .addInterceptor(challenge)
                .build()
        val request = Request.Builder().url("https://example.test/series").build()

        val error =
            assertFailsWith<IOException> {
                client.newCall(request).execute().close()
            }

        assertEquals("cloudflare challenge required", error.message)
        assertTrue(body.closed, "the rejected response body was not closed")
    }

    private object ThrowingSource : okio.Source {
        override fun read(
            sink: Buffer,
            byteCount: Long,
        ): Long = throw IOException("body read failed")

        override fun timeout(): okio.Timeout = okio.Timeout.NONE

        override fun close() = Unit
    }

    private class ThrowingBody : ResponseBody() {
        var closed = false

        override fun contentType(): MediaType? = null

        override fun contentLength(): Long = -1L

        override fun source(): BufferedSource = ThrowingSource.buffer()

        override fun close() {
            closed = true
        }
    }

    @Test
    fun `a response whose body cannot be peeked is still closed`() {
        val body = ThrowingBody()
        val broken =
            Interceptor { chain ->
                Response
                    .Builder()
                    .request(chain.request())
                    .protocol(Protocol.HTTP_1_1)
                    .code(503)
                    .message("Service Unavailable")
                    .body(body)
                    .build()
            }
        val client =
            OkHttpClient
                .Builder()
                .addInterceptor(CloudflareInterceptor())
                .addInterceptor(broken)
                .build()
        val request = Request.Builder().url("https://example.test/series").build()

        val error =
            assertFailsWith<IOException> {
                client.newCall(request).execute().close()
            }

        assertEquals("body read failed", error.message)
        assertTrue(body.closed, "the unreadable response body was not closed")
    }
}
