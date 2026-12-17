package dev.kaijutsu.android.ui

import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import dev.kaijutsu.android.core.MobileAskRow

private enum class LedgerFilter { NeedsYou, Open, History }

/**
 * Authenticated in-app Approval Ledger screen.
 *
 * Actions mirror `kaijutsu_present::asks::Offer` directly so Android never
 * invents authorization rules of its own.
 */
@Composable
fun LedgerScreen(
    asks: List<MobileAskRow>,
    onAllowOnce: (String) -> Unit,
    onDeny: (requestId: String, reason: String?) -> Unit,
    onJumpToContext: (String) -> Unit,
    onRefresh: (includeHistory: Boolean) -> Unit,
    modifier: Modifier = Modifier,
) {
    var filter by remember { mutableStateOf(LedgerFilter.NeedsYou) }
    var denyTarget by remember { mutableStateOf<MobileAskRow?>(null) }
    var denyReason by remember { mutableStateOf("") }

    val filtered = remember(asks, filter) {
        when (filter) {
            LedgerFilter.NeedsYou -> asks.filter { it.isOpen && it.offer.review }
            LedgerFilter.Open -> asks.filter { it.isOpen }
            LedgerFilter.History -> asks
        }
    }

    Column(modifier = modifier.fillMaxSize()) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 16.dp, vertical = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Row(
                modifier = Modifier
                    .weight(1f)
                    .horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                FilterChip(
                    selected = filter == LedgerFilter.NeedsYou,
                    onClick = { filter = LedgerFilter.NeedsYou },
                    label = { Text("Needs you") },
                )
                FilterChip(
                    selected = filter == LedgerFilter.Open,
                    onClick = { filter = LedgerFilter.Open },
                    label = { Text("Open") },
                )
                FilterChip(
                    selected = filter == LedgerFilter.History,
                    onClick = {
                        filter = LedgerFilter.History
                        onRefresh(true)
                    },
                    label = { Text("History") },
                )
            }
            IconButton(onClick = { onRefresh(filter == LedgerFilter.History) }) {
                Icon(Icons.Default.Refresh, contentDescription = "Refresh asks")
            }
        }

        LazyColumn(
            modifier = Modifier.fillMaxSize(),
            contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            if (filtered.isEmpty()) {
                item {
                    Text(
                        text = "No asks in this view.",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.padding(vertical = 24.dp),
                    )
                }
            } else {
                items(filtered, key = { it.requestId }) { ask ->
                    AskCard(
                        ask = ask,
                        onAllowOnce = { onAllowOnce(ask.requestId) },
                        onDenyClick = {
                            denyTarget = ask
                            denyReason = ""
                        },
                        onJumpToContext = { ask.contextId?.let(onJumpToContext) },
                    )
                }
            }
        }
    }

    denyTarget?.let { target ->
        AlertDialog(
            onDismissRequest = { denyTarget = null },
            title = { Text("Deny ask") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        text = target.description,
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    OutlinedTextField(
                        value = denyReason,
                        onValueChange = { denyReason = it },
                        label = { Text("Optional reason for the performer") },
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
            },
            confirmButton = {
                Button(onClick = {
                    onDeny(target.requestId, denyReason.trim().takeIf { it.isNotEmpty() })
                    denyTarget = null
                }) {
                    Text("Deny")
                }
            },
            dismissButton = {
                TextButton(onClick = { denyTarget = null }) {
                    Text("Cancel")
                }
            },
        )
    }
}

@Composable
private fun AskCard(
    ask: MobileAskRow,
    onAllowOnce: () -> Unit,
    onDenyClick: () -> Unit,
    onJumpToContext: () -> Unit,
) {
    Card(modifier = Modifier.fillMaxWidth()) {
        Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text(
                    text = listOfNotNull(ask.contextLabel, ask.performer).joinToString(" · "),
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.SemiBold,
                )
                Text(
                    text = "${ask.origin} · ${ask.status}",
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            if (ask.description.isNotBlank()) {
                Text(text = ask.description, style = MaterialTheme.typography.bodyMedium)
            }

            if (ask.statements.isNotEmpty()) {
                Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    ask.statements.forEach { stmt ->
                        Text(
                            text = stmt,
                            style = MaterialTheme.typography.bodySmall,
                            fontFamily = FontFamily.Monospace,
                        )
                    }
                }
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (ask.offer.review) {
                    Button(onClick = onAllowOnce) { Text("Allow once") }
                    OutlinedButton(onClick = onDenyClick) { Text("Deny") }
                }
                Spacer(Modifier.weight(1f))
                if (ask.contextId != null) {
                    TextButton(onClick = onJumpToContext) { Text("Open context") }
                }
            }
        }
    }
}
