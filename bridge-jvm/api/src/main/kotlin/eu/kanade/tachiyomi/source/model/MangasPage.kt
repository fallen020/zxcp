// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model

/** One page of series results and whether another page follows. */
data class MangasPage(
    val mangas: List<SManga>,
    val hasNextPage: Boolean,
)
