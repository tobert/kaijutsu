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
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp

/**
 * Pairing and connection setup sheet:
 * - Generates/displays this device's Ed25519 OpenSSH public key (protected by Android Keystore)
 * - Shows the single `kaijutsu-server add-key` command to enroll the phone
 * - Configures one tailnet host, port, and username
 */
@Composable
fun PairingSheet(
    deviceDisplayName: String,
    initialHost: String,
    initialPort: String,
    initialUsername: String,
    publicKeyOpenssh: String?,
    fingerprint: String?,
    unifiedPushEndpoint: String?,
    onGenerateKey: () -> Unit,
    onConnect: (host: String, port: Int, username: String) -> Unit,
) {
    var host by remember { mutableStateOf(initialHost) }
    var port by remember { mutableStateOf(initialPort) }
    var username by remember { mutableStateOf(initialUsername) }
    val context = LocalContext.current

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
                        val cmd = "kaijutsu-server add-key --as '$user' '$publicKeyOpenssh'"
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
                onConnect(host.trim(), port.toIntOrNull() ?: 2222, username.trim())
            },
            enabled = host.isNotBlank() && username.isNotBlank() && publicKeyOpenssh != null,
            modifier = Modifier.fillMaxWidth(),
        ) {
            Text("Save & Connect")
        }
    }
}
