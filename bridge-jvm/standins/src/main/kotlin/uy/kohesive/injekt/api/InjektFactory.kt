// SPDX-License-Identifier: GPL-3.0-or-later

package uy.kohesive.injekt.api

import java.lang.reflect.Type

/** The factory view of the registry that published extension code is compiled against. */
interface InjektFactory {
    /** Returns the registered instance for a type. */
    fun <R> getInstance(forType: Type): R
}
