// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model;

import java.util.List;

public final class MangasPage {
    private final List<SManga> mangas;
    private final boolean hasNextPage;

    public MangasPage(List<? extends SManga> mangas, boolean hasNextPage) {
        this.mangas = List.copyOf(mangas);
        this.hasNextPage = hasNextPage;
    }

    public List<SManga> getMangas() {
        return mangas;
    }

    public boolean getHasNextPage() {
        return hasNextPage;
    }
}
