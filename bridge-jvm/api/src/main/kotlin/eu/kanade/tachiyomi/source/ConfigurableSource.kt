// SPDX-License-Identifier: GPL-3.0-or-later

package eu.kanade.tachiyomi.source

import androidx.preference.PreferenceScreen

/** A source that can populate a preference screen. */
interface ConfigurableSource {
    /** Populates the given preference screen with this source's settings. */
    fun setupPreferenceScreen(screen: PreferenceScreen)
}
