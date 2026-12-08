// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.network

/** HTTP failure reported by a source request, carrying the status code. */
class HttpException(
    val code: Int,
) : IllegalStateException("HTTP error $code")
