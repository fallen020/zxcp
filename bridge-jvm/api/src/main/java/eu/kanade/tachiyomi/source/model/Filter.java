// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source.model;

import java.util.List;

public abstract class Filter<T> {
    public static final class Header extends Filter<Object> {
        private final String name;

        public Header(String name) {
            this.name = name;
        }

        public String getName() {
            return name;
        }
    }

    public static final class Separator extends Filter<Object> {}

    public static final class Select extends Filter<Integer> {
        private final String name;
        private final String[] values;
        private int state;

        public Select(String name, String[] values, int state) {
            this.name = name;
            this.values = values;
            this.state = state;
        }

        public String getName() {
            return name;
        }

        public String[] getValues() {
            return values;
        }

        public int getState() {
            return state;
        }

        public void setState(int value) {
            state = value;
        }
    }

    public static final class Text extends Filter<String> {
        private final String name;
        private String state;

        public Text(String name, String state) {
            this.name = name;
            this.state = state;
        }

        public String getName() {
            return name;
        }

        public String getState() {
            return state;
        }

        public void setState(String value) {
            state = value;
        }
    }

    public static final class CheckBox extends Filter<Boolean> {
        private final String name;
        private boolean state;

        public CheckBox(String name, boolean state) {
            this.name = name;
            this.state = state;
        }

        public String getName() {
            return name;
        }

        public boolean getState() {
            return state;
        }

        public void setState(boolean value) {
            state = value;
        }
    }

    public static final class TriState extends Filter<Integer> {
        public static final int IGNORE = 0;
        public static final int INCLUDE = 1;
        public static final int EXCLUDE = 2;

        private final String name;
        private int state;

        public TriState(String name, int state) {
            this.name = name;
            this.state = state;
        }

        public String getName() {
            return name;
        }

        public int getState() {
            return state;
        }

        public void setState(int value) {
            state = value;
        }
    }

    public static final class Group extends Filter<List<?>> {
        private final String name;
        private final List<Filter<?>> filters;

        public Group(String name, List<Filter<?>> filters) {
            this.name = name;
            this.filters = filters;
        }

        public String getName() {
            return name;
        }

        public List<Filter<?>> getFilters() {
            return filters;
        }
    }

    public static final class Sort extends Filter<Integer> {
        private final String name;
        private final String[] values;
        private int state;

        public Sort(String name, String[] values, int state) {
            this.name = name;
            this.values = values;
            this.state = state;
        }

        public String getName() {
            return name;
        }

        public String[] getValues() {
            return values;
        }

        public int getState() {
            return state;
        }

        public void setState(int value) {
            state = value;
        }

        public static final class Selection {
            private final String value;
            private final boolean ascending;

            public Selection(String value, boolean ascending) {
                this.value = value;
                this.ascending = ascending;
            }

            public String getValue() {
                return value;
            }

            public boolean getAscending() {
                return ascending;
            }
        }
    }
}
