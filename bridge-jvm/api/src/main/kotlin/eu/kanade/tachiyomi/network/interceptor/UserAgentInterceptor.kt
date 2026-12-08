// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.network.interceptor

import okhttp3.Interceptor
import okhttp3.Response

/** Adds a default user agent to requests that do not carry one. */
class UserAgentInterceptor(
    private val userAgent: String,
) : Interceptor {
    override fun intercept(chain: Interceptor.Chain): Response {
        val request = chain.request()
        if (request.header("User-Agent") != null) {
            return chain.proceed(request)
        }
        return chain.proceed(
            request
                .newBuilder()
                .header("User-Agent", userAgent)
                .build(),
        )
    }
}
