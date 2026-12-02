// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model;

import java.util.List;

public final class SMangaUpdate {
    private final SManga manga;
    private final List<SChapter> chapters;

    public SMangaUpdate(SManga manga, List<? extends SChapter> chapters) {
        this.manga = manga;
        this.chapters = List.copyOf(chapters);
    }

    public SManga getManga() {
        return manga;
    }

    public List<SChapter> getChapters() {
        return chapters;
    }
}
