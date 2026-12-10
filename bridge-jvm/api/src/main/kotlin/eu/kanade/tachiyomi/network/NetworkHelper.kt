// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.network

import android.content.Context
import eu.kanade.tachiyomi.network.interceptor.CloudflareInterceptor
import eu.kanade.tachiyomi.network.interceptor.IgnoreGzipInterceptor
import eu.kanade.tachiyomi.network.interceptor.UncaughtExceptionInterceptor
import eu.kanade.tachiyomi.network.interceptor.UserAgentInterceptor
import okhttp3.OkHttpClient
import okhttp3.brotli.BrotliInterceptor

/** Network service supplied by the host to online sources. */
class NetworkHelper(
    val context: Context,
) {
    /** HTTP client shared by sources that do not customize their own. */
    val client: OkHttpClient =
        OkHttpClient
            .Builder()
            .addInterceptor(UncaughtExceptionInterceptor())
            .addInterceptor(UserAgentInterceptor(DEFAULT_USER_AGENT))
            .addInterceptor(CloudflareInterceptor())
            .addInterceptor(IgnoreGzipInterceptor())
            .addInterceptor(BrotliInterceptor)
            .build()

    /** Client for requests that need the bot-protection interceptor path. */
    @Deprecated("The provided regular client should have cloudflare handling capability")
    val cloudflareClient: OkHttpClient
        get() = client

    companion object {
        const val DEFAULT_USER_AGENT =
            "Mozilla/5.0 (Linux; Android 13; Pixel 7) AppleWebKit/537.36 " +
                "(KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36"
    }
}
