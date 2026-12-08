// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model;

import kotlinx.serialization.json.JsonObject;

final class SMangaImpl implements SManga {
    private String url = "";
    private String title = "";
    private String thumbnailUrl = "";
    private String artist = "";
    private String author = "";
    private int status = SManga.UNKNOWN;
    private String description = "";
    private String genre = "";
    private UpdateStrategy strategy = UpdateStrategy.ALWAYS_UPDATE;
    private JsonObject memo = new JsonObject(java.util.Map.of());
    private boolean initialized;

    @Override
    public String getUrl() {
        return url;
    }

    @Override
    public void setUrl(String value) {
        url = orEmpty(value);
    }

    @Override
    public String getTitle() {
        return title;
    }

    @Override
    public void setTitle(String value) {
        title = orEmpty(value);
    }

    @Override
    public String getThumbnail_url() {
        return thumbnailUrl;
    }

    @Override
    public void setThumbnail_url(String value) {
        thumbnailUrl = orEmpty(value);
    }

    @Override
    public String getArtist() {
        return artist;
    }

    @Override
    public void setArtist(String value) {
        artist = orEmpty(value);
    }

    @Override
    public String getAuthor() {
        return author;
    }

    @Override
    public void setAuthor(String value) {
        author = orEmpty(value);
    }

    @Override
    public int getStatus() {
        return status;
    }

    @Override
    public void setStatus(int value) {
        status = value;
    }

    @Override
    public String getDescription() {
        return description;
    }

    @Override
    public void setDescription(String value) {
        description = orEmpty(value);
    }

    @Override
    public String getGenre() {
        return genre;
    }

    @Override
    public void setGenre(String value) {
        genre = orEmpty(value);
    }

    @Override
    public UpdateStrategy getUpdate_strategy() {
        return strategy;
    }

    @Override
    public void setUpdate_strategy(UpdateStrategy value) {
        strategy = value;
    }

    @Override
    public JsonObject getMemo() {
        return memo;
    }

    @Override
    public void setMemo(JsonObject value) {
        memo = value;
    }

    @Override
    public boolean getInitialized() {
        return initialized;
    }

    @Override
    public void setInitialized(boolean value) {
        initialized = value;
    }

    private static String orEmpty(String value) {
        return value == null ? "" : value;
    }
}
