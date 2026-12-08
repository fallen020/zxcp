// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.network.interceptor

import okhttp3.Interceptor
import okhttp3.Response
import java.io.IOException

/** Writes request failures to stderr before letting them reach the caller. */
class UncaughtExceptionInterceptor : Interceptor {
    override fun intercept(chain: Interceptor.Chain): Response =
        try {
            chain.proceed(chain.request())
        } catch (error: IOException) {
            logFailure(error)
            throw error
        } catch (error: RuntimeException) {
            logFailure(error)
            throw error
        }

    private fun logFailure(error: Exception) {
        System.err.println(error.stackTraceToString())
    }
}
