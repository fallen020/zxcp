// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model;

import android.net.Uri;

public final class Page {
    private final int index;
    private final String url;
    private String imageUrl;
    private Uri uri;

    public Page(int index, String url, String imageUrl, Uri uri) {
        this.index = index;
        this.url = url;
        this.imageUrl = imageUrl;
        this.uri = uri;
    }

    public int getIndex() {
        return index;
    }

    public String getUrl() {
        return url;
    }

    public String getImageUrl() {
        return imageUrl;
    }

    public void setImageUrl(String value) {
        imageUrl = value;
    }

    public Uri getUri() {
        return uri;
    }

    public void setUri(Uri value) {
        uri = value;
    }
}
