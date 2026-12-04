// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model;

import kotlinx.serialization.json.JsonObject;

// Accessor names match the published source API.
public interface SManga {
    int UNKNOWN = 0;
    int ONGOING = 1;
    int COMPLETED = 2;
    int LICENSED = 3;
    int PUBLISHING_FINISHED = 4;
    int CANCELLED = 5;
    int ON_HIATUS = 6;

    Companion Companion = new Companion();

    String getUrl();

    void setUrl(String value);

    String getTitle();

    void setTitle(String value);

    String getThumbnail_url();

    void setThumbnail_url(String value);

    String getArtist();

    void setArtist(String value);

    String getAuthor();

    void setAuthor(String value);

    int getStatus();

    void setStatus(int value);

    String getDescription();

    void setDescription(String value);

    String getGenre();

    void setGenre(String value);

    UpdateStrategy getUpdate_strategy();

    void setUpdate_strategy(UpdateStrategy value);

    JsonObject getMemo();

    void setMemo(JsonObject value);

    boolean getInitialized();

    void setInitialized(boolean value);

    static SManga createManga() {
        return new SMangaImpl();
    }

    final class Companion {
        private Companion() {}

        public SManga create() {
            return new SMangaImpl();
        }
    }
}
