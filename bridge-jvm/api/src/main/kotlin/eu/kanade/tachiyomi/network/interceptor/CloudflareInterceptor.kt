// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.network.interceptor

import okhttp3.Interceptor
import okhttp3.Response
import java.io.IOException

/** Fails requests that draw a bot-protection challenge instead of content. */
class CloudflareInterceptor : Interceptor {
    override fun intercept(chain: Interceptor.Chain): Response {
        val response = chain.proceed(chain.request())
        val challenge =
            try {
                isChallenge(response)
            } catch (error: IOException) {
                response.close()
                throw error
            }
        if (challenge) {
            response.close()
            throw IOException("cloudflare challenge required")
        }
        return response
    }

    private fun isChallenge(response: Response): Boolean {
        if (response.code != HTTP_FORBIDDEN && response.code != HTTP_SERVICE_UNAVAILABLE) {
            return false
        }
        if (response.header("cf-mitigated")?.contains("challenge") == true) {
            return true
        }
        val body = response.peekBody(PEEK_BYTES).string()
        return body.contains("challenge-platform") || body.contains("/cdn-cgi/challenge")
    }

    private companion object {
        const val HTTP_FORBIDDEN = 403
        const val HTTP_SERVICE_UNAVAILABLE = 503
        const val PEEK_BYTES = 4096L
    }
}
