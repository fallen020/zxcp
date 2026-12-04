// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source

/** A source that catalogues one language. */
interface CatalogueSource : Source {
    val lang: String
}
