// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model;

import kotlinx.serialization.json.JsonObject;

// Accessor names match the published source API.
public interface SChapter {
    Companion Companion = new Companion();

    String getUrl();

    void setUrl(String value);

    String getName();

    void setName(String value);

    float getChapter_number();

    void setChapter_number(float value);

    String getScanlator();

    void setScanlator(String value);

    long getDate_upload();

    void setDate_upload(long value);

    JsonObject getMemo();

    void setMemo(JsonObject value);

    static SChapter createChapter() {
        return new SChapterImpl();
    }

    final class Companion {
        private Companion() {}

        public SChapter create() {
            return new SChapterImpl();
        }
    }
}
