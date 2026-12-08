// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.network.interceptor

import okhttp3.Interceptor
import okhttp3.Response

/** Strips a caller-supplied content encoding before the request is sent. */
class IgnoreGzipInterceptor : Interceptor {
    override fun intercept(chain: Interceptor.Chain): Response {
        val request =
            chain
                .request()
                .newBuilder()
                .removeHeader("Accept-Encoding")
                .build()
        return chain.proceed(request)
    }
}
