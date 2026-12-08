// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model;

import java.util.AbstractList;
import java.util.List;

public final class FilterList extends AbstractList<Filter<?>> {
    private final List<Filter<?>> list;

    public FilterList(List<? extends Filter<?>> list) {
        this.list = List.copyOf(list);
    }

    public FilterList(Filter<?>... filters) {
        this.list = List.of(filters);
    }

    public List<Filter<?>> getList() {
        return list;
    }

    @Override
    public Filter<?> get(int index) {
        return list.get(index);
    }

    @Override
    public int size() {
        return list.size();
    }

    /** Returns the size through the descriptor published by the source API. */
    public int getSize() {
        return list.size();
    }

    /** Returns the backing list through the descriptor published by the source API. */
    public List<Filter<?>> component1() {
        return list;
    }

    /** Copies this list with the given filters through the published descriptor. */
    public FilterList copy(List<? extends Filter<?>> filters) {
        return new FilterList(filters);
    }
}
