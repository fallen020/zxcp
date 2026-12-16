// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model;

import kotlinx.serialization.json.JsonObject;

final class SChapterImpl implements SChapter {
    private String url = "";
    private String name = "";
    private float number;
    private String scanlator = "";
    private long upload;
    private JsonObject memo = new JsonObject(java.util.Map.of());

    @Override
    public String getUrl() {
        return url;
    }

    @Override
    public void setUrl(String value) {
        url = orEmpty(value);
    }

    @Override
    public String getName() {
        return name;
    }

    @Override
    public void setName(String value) {
        name = orEmpty(value);
    }

    @Override
    public float getChapter_number() {
        return number;
    }

    @Override
    public void setChapter_number(float value) {
        number = value;
    }

    @Override
    public String getScanlator() {
        return scanlator;
    }

    @Override
    public void setScanlator(String value) {
        scanlator = orEmpty(value);
    }

    @Override
    public long getDate_upload() {
        return upload;
    }

    @Override
    public void setDate_upload(long value) {
        upload = value;
    }

    @Override
    public JsonObject getMemo() {
        return memo;
    }

    @Override
    public void setMemo(JsonObject value) {
        memo = value;
    }

    private static String orEmpty(String value) {
        return value == null ? "" : value;
    }
}
