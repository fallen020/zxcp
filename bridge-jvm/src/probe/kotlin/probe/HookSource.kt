// SPDX-License-Identifier: GPL-3.0-or-later

package probe

import android.content.Context
import android.preference.PreferenceManager
import androidx.preference.EditTextPreference
import androidx.preference.ListPreference
import androidx.preference.PreferenceScreen
import androidx.preference.SwitchPreferenceCompat
import eu.kanade.tachiyomi.network.GET
import eu.kanade.tachiyomi.source.ConfigurableSource
import eu.kanade.tachiyomi.source.model.Filter
import eu.kanade.tachiyomi.source.model.FilterList
import eu.kanade.tachiyomi.source.model.MangasPage
import eu.kanade.tachiyomi.source.model.Page
import eu.kanade.tachiyomi.source.model.SChapter
import eu.kanade.tachiyomi.source.model.SManga
import eu.kanade.tachiyomi.source.online.HttpSource
import okhttp3.Request
import okhttp3.Response
import java.net.URLEncoder

/** Hook-pattern probe source exercising browse, search, filters, pages, and preferences through the published hooks. */
class HookSource :
    HttpSource(),
    ConfigurableSource {
    override val name: String = "Probe Hook"
    override val lang: String = "en"
    override val supportsLatest: Boolean = true

    override val baseUrl: String
        get() = System.getProperty("zxcp.probe.baseUrl") ?: "http://127.0.0.1:9"

    override fun getFilterList(): FilterList =
        FilterList(
            listOf(
                object : Filter.Text("Author", "") {},
                object : Filter.Select<String>("Genre", arrayOf("All", "Action"), 0) {},
                object : Filter.CheckBox("Ongoing", false) {},
                object : Filter.TriState("Completed", Filter.TriState.STATE_IGNORE) {},
                object : Filter.Sort("Order", arrayOf("Latest", "Oldest")) {},
                object : Filter.Header("Heading") {},
                object : Filter.Separator() {},
                object : Filter.Group<Filter<*>>("More", listOf(object : Filter.Text("Tag", "") {})) {},
            ),
        )

    @Deprecated("Published deprecated hook")
    override fun popularMangaRequest(page: Int): Request = GET("$baseUrl/popular?page=$page", headers)

    @Deprecated("Published deprecated hook")
    // The destructuring and copy calls below deliberately exercise the deprecated
    // published MangasPage surface so linkage against it stays proven.
    @Suppress("DEPRECATION")
    override fun popularMangaParse(response: Response): MangasPage {
        val page = MangasPage(parseSeries(response.body.string()), false)
        val (mangas, _) = page
        return MangasPage(mangas, false).copy()
    }

    @Deprecated("Published deprecated hook")
    override fun latestUpdatesRequest(page: Int): Request = GET("$baseUrl/latest?page=$page", headers)

    @Deprecated("Published deprecated hook")
    override fun latestUpdatesParse(response: Response): MangasPage = MangasPage(parseSeries(response.body.string()), false)

    @Deprecated("Published deprecated hook")
    override fun searchMangaRequest(
        page: Int,
        query: String,
        filters: FilterList,
    ): Request {
        val effective = filters.copy()
        val author = effective.filterIsInstance<Filter.Text>().firstOrNull { it.name == "Author" }?.state ?: ""
        val sort = effective.filterIsInstance<Filter.Sort>().firstOrNull { it.name == "Order" }
        val tag =
            effective
                .filterIsInstance<Filter.Group<*>>()
                .singleOrNull()
                ?.state
                ?.filterIsInstance<Filter.Text>()
                ?.firstOrNull { it.name == "Tag" }
                ?.state
                ?: ""
        val encodedAuthor = URLEncoder.encode(author, Charsets.UTF_8.name())
        val encodedQuery = URLEncoder.encode(query, Charsets.UTF_8.name())
        val encodedTag = URLEncoder.encode(tag, Charsets.UTF_8.name())
        return GET(
            "$baseUrl/search?q=$encodedQuery&page=$page&author=$encodedAuthor" +
                "&sort=${sort?.state?.index ?: 0}&asc=${sort?.state?.ascending ?: true}&tag=$encodedTag",
            headers,
        )
    }

    @Deprecated("Published deprecated hook")
    override fun searchMangaParse(response: Response): MangasPage = MangasPage(parseSeries(response.body.string()), false)

    @Deprecated("Published deprecated hook")
    override fun mangaDetailsRequest(manga: SManga): Request = GET("$baseUrl${manga.url}", headers)

    @Deprecated("Published deprecated hook")
    override fun mangaDetailsParse(response: Response): SManga {
        val parts = response.body.string().split("|")
        val preferences = PreferenceManager.getDefaultSharedPreferences(Context())
        val enabled = preferences.getBoolean("probe_enabled", false)
        return SManga.create().apply {
            title = parts.getOrElse(0) { "" } + if (enabled) " [enabled]" else ""
            description = parts.getOrElse(1) { "" }
            author = parts.getOrElse(2) { "" }
            artist = parts.getOrElse(3) { "" }
            genre = parts.getOrElse(4) { "" }
            status = parts.getOrElse(5) { "0" }.toIntOrNull() ?: SManga.UNKNOWN
        }
    }

    @Deprecated("Published deprecated hook")
    override fun chapterListRequest(manga: SManga): Request = GET("$baseUrl${manga.url}/chapters", headers)

    @Deprecated("Published deprecated hook")
    override fun chapterListParse(response: Response): List<SChapter> =
        response.body
            .string()
            .lines()
            .filter(String::isNotBlank)
            .map { line ->
                val parts = line.split("|")
                SChapter.create().apply {
                    name = parts.getOrElse(0) { "" }
                    url = parts.getOrElse(1) { "" }
                    setUrlWithoutDomain(url)
                    scanlator = parts.getOrElse(2) { "" }
                    chapter_number = parts.getOrElse(3) { "0" }.toFloatOrNull() ?: 0f
                    date_upload = parts.getOrElse(4) { "0" }.toLongOrNull() ?: 0L
                }
            }

    @Deprecated("Published deprecated hook")
    override fun pageListParse(response: Response): List<Page> =
        response.body
            .string()
            .lines()
            .filter(String::isNotBlank)
            .mapIndexed { index, path -> Page(index, "$baseUrl$path") }

    @Deprecated("Published deprecated hook")
    override fun imageUrlRequest(page: Page): Request {
        val encoded = URLEncoder.encode(page.url, Charsets.UTF_8.name())
        return GET("$baseUrl/image-url?index=${page.index}&page=$encoded", headers)
    }

    @Deprecated("Published deprecated hook")
    override fun imageUrlParse(response: Response): String = response.body.string().trim()

    @Deprecated("Published deprecated hook")
    override fun prepareNewChapter(
        chapter: SChapter,
        manga: SManga,
    ) {
        chapter.chapter_number = 42f
    }

    override fun setupPreferenceScreen(screen: PreferenceScreen) {
        val context = screen.context
        val preferences = PreferenceManager.getDefaultSharedPreferences(context)

        val enabled = SwitchPreferenceCompat(context)
        enabled.key = "probe_enabled"
        enabled.title = "Probe enabled"
        enabled.summary = "Append a marker to series titles"
        enabled.setChecked(preferences.getBoolean("probe_enabled", false))
        screen.addPreference(enabled)

        val domain = EditTextPreference(context)
        domain.key = "probe_domain"
        domain.title = "Probe domain"
        domain.text = preferences.getString("probe_domain", "") ?: ""
        screen.addPreference(domain)

        val mode = ListPreference(context)
        mode.key = "probe_mode"
        mode.title = "Probe mode"
        mode.entries = arrayOf<CharSequence>("Compact", "Full")
        mode.entryValues = arrayOf<CharSequence>("compact", "full")
        mode.value = preferences.getString("probe_mode", "compact")
        screen.addPreference(mode)
    }

    private fun parseSeries(body: String): List<SManga> =
        body
            .lines()
            .filter(String::isNotBlank)
            .map { line ->
                val parts = line.split("|")
                SManga.create().apply {
                    title = parts.getOrElse(0) { "" }
                    url = parts.getOrElse(1) { "" }
                    thumbnail_url = parts.getOrElse(2) { "" }
                }
            }
}
