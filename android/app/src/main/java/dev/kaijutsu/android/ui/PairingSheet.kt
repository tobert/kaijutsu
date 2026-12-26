package dev.kaijutsu.android.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.QrCodeScanner
import androidx.compose.material.icons.filled.VpnKey
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Button
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExposedDropdownMenuAnchorType
import androidx.compose.material3.ExposedDropdownMenuBox
import androidx.compose.material3.ExposedDropdownMenuDefaults
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import dev.kaijutsu.android.core.SavedServer
import dev.kaijutsu.android.core.TailscaleStatus

/**
 * Pairing and connection setup sheet:
 * - Live Tailscale VPN / MagicDNS domain status
 * - Saved servers dropdown + one-tap QR pairing (`kaijutsu-server pair-qr`)
 * - Device Ed25519 OpenSSH public key (protected by Android Keystore) + copy add-key command
 * - Host, port, character/username, optional friendly name, and optional pinned host-key fingerprint
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun PairingSheet(
    deviceDisplayName: String,
    tailscaleStatus: TailscaleStatus,
    savedServers: List<SavedServer>,
    prefillServer: SavedServer?,
    prefillVersion: Long,
    initialHost: String,
    initialPort: String,
    initialUsername: String,
    initialPinnedFingerprint: String?,
    publicKeyOpenssh: String?,
    fingerprint: String?,
    unifiedPushEndpoint: String?,
    onGenerateKey: () -> Unit,
    onScanQr: () -> Unit,
    onRemoveSavedServer: (SavedServer) -> Unit,
    onConnect: (SavedServer) -> Unit,
) {
    var name by remember { mutableStateOf(prefillServer?.name ?: initialHost) }
    var host by remember { mutableStateOf(prefillServer?.host ?: initialHost) }
    var port by remember { mutableStateOf((prefillServer?.port ?: initialPort.toIntOrNull() ?: 2222).toString()) }
    var username by remember { mutableStateOf(prefillServer?.username ?: initialUsername) }
    var pinnedFp by remember { mutableStateOf(prefillServer?.pinnedFingerprint ?: initialPinnedFingerprint) }
    var dropdownExpanded by remember { mutableStateOf(false) }
    val context = LocalContext.current

    LaunchedEffect(prefillVersion) {
        if (prefillVersion > 0L && prefillServer != null) {
            name = prefillServer.name
            host = prefillServer.host
            port = prefillServer.port.toString()
            username = prefillServer.username
            pinnedFp = prefillServer.pinnedFingerprint
        }
    }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .verticalScroll(rememberScrollState())
            .imePadding()
            .padding(20.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(
            text = "Pair $deviceDisplayName with Kaijutsu",
            style = MaterialTheme.typography.titleLarge,
        )

        // Live Tailscale VPN indicator (uses ConnectivityManager LinkProperties, no API key).
        Surface(
            color = if (tailscaleStatus.vpnActive) {
                MaterialTheme.colorScheme.secondaryContainer
            } else {
                MaterialTheme.colorScheme.surfaceContainerHigh
            },
            shape = MaterialTheme.shapes.small,
            modifier = Modifier.fillMaxWidth(),
        ) {
            Row(
                modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Icon(Icons.Default.VpnKey, contentDescription = null, modifier = Modifier.size(16.dp))
                Text(
                    text = if (tailscaleStatus.vpnActive) {
                        val domain = tailscaleStatus.tailnetDomain
                        if (!domain.isNullOrBlank()) "Tailscale VPN: active ($domain)" else "Tailscale VPN: active"
                    } else {
                        "Tailscale VPN: not detected (enable Tailscale for tailnet hosts)"
                    },
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        }

        // QR scan + Saved servers picker
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            FilledTonalButton(
                onClick = onScanQr,
                modifier = Modifier.fillMaxWidth(),
            ) {
                Icon(Icons.Default.QrCodeScanner, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(8.dp))
                Text("Scan pairing QR (kaijutsu-server pair-qr)")
            }
        }

        if (savedServers.isNotEmpty()) {
            ExposedDropdownMenuBox(
                expanded = dropdownExpanded,
                onExpandedChange = { dropdownExpanded = it },
                modifier = Modifier.fillMaxWidth(),
            ) {
                OutlinedTextField(
                    value = savedServers.firstOrNull {
                        it.host.equals(host.trim(), ignoreCase = true) && it.port == (port.toIntOrNull() ?: 2222)
                    }?.displayTitle ?: "Select a saved server…",
                    onValueChange = {},
                    readOnly = true,
                    label = { Text("Saved servers") },
                    trailingIcon = { ExposedDropdownMenuDefaults.TrailingIcon(expanded = dropdownExpanded) },
                    modifier = Modifier
                        .fillMaxWidth()
                        .menuAnchor(ExposedDropdownMenuAnchorType.PrimaryNotEditable),
                )
                ExposedDropdownMenu(
                    expanded = dropdownExpanded,
                    onDismissRequest = { dropdownExpanded = false },
                ) {
                    savedServers.forEach { server ->
                        DropdownMenuItem(
                            text = {
                                Column {
                                    Text(server.displayTitle, style = MaterialTheme.typography.bodyMedium)
                                    Text(
                                        text = buildString {
                                            append(server.username)
                                            if (!server.pinnedFingerprint.isNullOrBlank()) {
                                                append(" · pinned")
                                            }
                                        },
                                        style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                }
                            },
                            trailingIcon = {
                                IconButton(onClick = { onRemoveSavedServer(server) }) {
                                    Icon(Icons.Default.Delete, contentDescription = "Remove saved server")
                                }
                            },
                            onClick = {
                                name = server.name
                                host = server.host
                                port = server.port.toString()
                                username = server.username
                                pinnedFp = server.pinnedFingerprint
                                dropdownExpanded = false
                            },
                        )
                    }
                }
            }
        }

        if (publicKeyOpenssh == null) {
            Text(
                text = "Generate a revocable Ed25519 device key stored in Android Keystore.",
                style = MaterialTheme.typography.bodyMedium,
            )
            Button(onClick = onGenerateKey) {
                Text("Generate device key")
            }
        } else {
            Text(
                text = "Device fingerprint: ${fingerprint.orEmpty()}",
                style = MaterialTheme.typography.labelMedium,
                fontFamily = FontFamily.Monospace,
            )
            Text(
                text = publicKeyOpenssh,
                style = MaterialTheme.typography.bodySmall,
                fontFamily = FontFamily.Monospace,
            )
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedButton(
                    onClick = {
                        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                        cm.setPrimaryClip(ClipData.newPlainText("Kaijutsu SSH public key", publicKeyOpenssh))
                    },
                ) {
                    Text("Copy public key")
                }
                OutlinedButton(
                    onClick = {
                        val user = username.trim().ifEmpty { "console" }
                        val fp = fingerprint?.trim().orEmpty()
                        val escKey = publicKeyOpenssh.replace("'", "'\\''")
                        val escUser = user.replace("'", "'\\''")
                        val roleArgs = if (fp.isNotEmpty()) {
                            val escFp = fp.replace("'", "'\\''")
                            " --role user --fingerprint '$escFp'"
                        } else {
                            ""
                        }
                        val cmd = "printf '%s\\n' '$escKey' > /tmp/kaijutsu-device.pub && " +
                            "kaijutsu-server add-key /tmp/kaijutsu-device.pub --as '$escUser'$roleArgs && " +
                            "rm -f /tmp/kaijutsu-device.pub"
                        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                        cm.setPrimaryClip(ClipData.newPlainText("Kaijutsu add-key command", cmd))
                    },
                ) {
                    Text("Copy add-key cmd")
                }
            }
        }

        OutlinedTextField(
            value = host,
            onValueChange = { host = it },
            label = { Text("Server host (tailnet or IP)") },
            singleLine = true,
            modifier = Modifier.fillMaxWidth(),
        )

        // Convenience chip to append detected tailnet suffix when typing a short hostname.
        val domain = tailscaleStatus.tailnetDomain
        val trimmedHost = host.trim()
        if (!domain.isNullOrBlank() && trimmedHost.isNotEmpty() && !trimmedHost.contains('.') && !trimmedHost.contains(':')) {
            AssistChip(
                onClick = { host = "$trimmedHost.$domain" },
                label = { Text("Use $trimmedHost.$domain") },
            )
        }

        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            OutlinedTextField(
                value = port,
                onValueChange = { port = it.filter(Char::isDigit) },
                label = { Text("Port") },
                singleLine = true,
                modifier = Modifier.weight(1f),
            )
            OutlinedTextField(
                value = username,
                onValueChange = { username = it },
                label = { Text("Character / SSH user") },
                singleLine = true,
                modifier = Modifier.weight(2f),
            )
        }

        OutlinedTextField(
            value = name,
            onValueChange = { name = it },
            label = { Text("Label (optional)") },
            singleLine = true,
            modifier = Modifier.fillMaxWidth(),
        )

        pinnedFp?.takeIf { it.isNotBlank() }?.let { fp ->
            Surface(
                color = MaterialTheme.colorScheme.tertiaryContainer,
                shape = MaterialTheme.shapes.small,
                modifier = Modifier.fillMaxWidth(),
            ) {
                Row(
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = "Pinned host key: $fp",
                        style = MaterialTheme.typography.labelSmall,
                        fontFamily = FontFamily.Monospace,
                        modifier = Modifier.weight(1f),
                    )
                    IconButton(onClick = { pinnedFp = null }, modifier = Modifier.size(28.dp)) {
                        Icon(Icons.Default.Close, contentDescription = "Clear pinned host key", modifier = Modifier.size(16.dp))
                    }
                }
            }
        }

        unifiedPushEndpoint?.let { ep ->
            Text(
                text = "UnifiedPush endpoint: $ep",
                style = MaterialTheme.typography.bodySmall,
                fontFamily = FontFamily.Monospace,
            )
        }

        Spacer(Modifier.height(4.dp))
        Button(
            onClick = {
                val cleanHost = host.trim()
                val cleanName = name.trim().ifEmpty { cleanHost }
                onConnect(
                    SavedServer(
                        name = cleanName,
                        host = cleanHost,
                        port = port.toIntOrNull() ?: 2222,
                        username = username.trim(),
                        pinnedFingerprint = pinnedFp?.trim()?.takeIf { it.isNotEmpty() },
                    )
                )
            },
            enabled = host.isNotBlank() && username.isNotBlank() && publicKeyOpenssh != null,
            modifier = Modifier.fillMaxWidth(),
        ) {
            Text("Save & Connect")
        }
    }
}
