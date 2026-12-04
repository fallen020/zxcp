// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source

/** Creates the sources published by one extension. */
fun interface SourceFactory {
    fun createSources(): List<Source>
}
