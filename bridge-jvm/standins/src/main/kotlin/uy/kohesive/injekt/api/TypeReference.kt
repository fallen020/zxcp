// SPDX-License-Identifier: GPL-3.0-or-later

package uy.kohesive.injekt.api

import java.lang.reflect.Type

/** A typed reference to a registered service type. */
interface TypeReference<T> {
    /** The reflected service type. */
    val type: Type
}
