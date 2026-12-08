// SPDX-License-Identifier: GPL-3.0-or-later

package android.preference

import android.content.Context
import android.content.InMemorySharedPreferences
import android.content.SharedPreferences
import java.util.concurrent.ConcurrentHashMap

/** Entry point extensions use to reach their settings stores. */
class PreferenceManager {
    companion object {
        private val STORES = ConcurrentHashMap<String, SharedPreferences>()

        /** Returns the default in-memory preferences for the context package. */
        @JvmStatic
        fun getDefaultSharedPreferences(context: Context): SharedPreferences = storeFor(context.getPackageName() + "_preferences")

        /** Returns the named in-memory preferences store, creating it on first use. */
        @JvmStatic
        fun getSharedPreferences(
            context: Context,
            name: String,
        ): SharedPreferences = storeFor(name)

        private fun storeFor(name: String): SharedPreferences = STORES.computeIfAbsent(name) { InMemorySharedPreferences() }
    }
}
