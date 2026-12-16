// SPDX-License-Identifier: GPL-3.0-or-later

package uy.kohesive.injekt

import uy.kohesive.injekt.api.InjektScope

/** The shared registry extensions look host services up in. */
@Suppress("ktlint:standard:property-naming") // published registry name extensions link against
var Injekt: InjektScope = InjektScope()

/** Defers reading a service from the shared registry until first access. */
inline fun <reified T> injectLazy(): Lazy<T> = lazy { Injekt.getInstance(T::class.java) }
