// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

import kotlinx.serialization.Serializable

/** Wire version agreed by the CLI and the host. */
const val PROTOCOL_VERSION = 1

const val BRIDGE_VERSION = "0.1.0"

/** Wire code for the 1.6 API. */
const val LIBRARY_VERSION_1_6 = 6

/** Extension Library Versions this host can load, as minor numbers of 1.x versions. */
val SUPPORTED_LIBRARY_VERSIONS = listOf(LIBRARY_VERSION_1_6)

@Serializable
data class SourceInfo(
    val id: String,
    val name: String,
    val language: String,
)

@Serializable
data class SeriesInfo(
    val url: String,
    val title: String,
    val thumbnailUrl: String,
    val artist: String,
    val author: String,
    val status: Int,
    val description: String,
    val genre: String,
)

@Serializable
data class ChapterInfo(
    val url: String,
    val name: String,
    val chapterNumber: Float,
    val scanlator: String,
    val dateUpload: Long,
)

@Serializable
data class MangasPageInfo(
    val mangas: List<SeriesInfo>,
    val hasNextPage: Boolean,
)

@Serializable
data class SeriesUpdateInfo(
    val manga: SeriesInfo,
    val chapters: List<ChapterInfo>,
)

/** One page of a chapter, before the image URL is resolved. */
@Serializable
data class PageInfo(
    val index: Int,
    val url: String,
    val imageUrl: String?,
    val headers: Map<String, List<String>> = emptyMap(),
)
