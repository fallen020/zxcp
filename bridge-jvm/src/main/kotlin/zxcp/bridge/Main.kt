// SPDX-License-Identifier: GPL-3.0-or-later

package zxcp.bridge

/** Entry point: protocol frames on stdout, diagnostics on stderr. */
fun main() {
    System
        .getenv("ZXCP_DATA_DIR")
        ?.takeIf(String::isNotBlank)
        ?.let { dataDir ->
            if (System.getProperty("zxcp.dataDir") == null) {
                System.setProperty("zxcp.dataDir", dataDir)
            }
        }
    val protocolOut = System.out
    System.setOut(System.err)
    BridgeServer().serve(System.`in`, protocolOut)
}
