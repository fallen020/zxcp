// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

/** Entry point: protocol frames on stdout, diagnostics on stderr. */
fun main() {
    val protocolOut = System.out
    System.setOut(System.err)
    BridgeServer().serve(System.`in`, protocolOut)
}
