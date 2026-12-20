package li.rajeshgo.sm.ui.watch

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.widget.Toast
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Badge
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.launch
import li.rajeshgo.sm.ui.theme.Amber
import li.rajeshgo.sm.ui.theme.Border
import li.rajeshgo.sm.ui.theme.Cyan
import li.rajeshgo.sm.ui.theme.CyanDeep
import li.rajeshgo.sm.ui.theme.PanelElevated
import li.rajeshgo.sm.ui.theme.Rose
import li.rajeshgo.sm.ui.theme.TextMuted
import li.rajeshgo.sm.ui.theme.TextSecondary

/** The doc header's Share button (H1): the badge counts active shares. */
@Composable
fun DocShareButton(count: Int, onClick: () -> Unit) {
    OutlinedButton(onClick = onClick, contentPadding = PaddingValues(horizontal = 10.dp, vertical = 2.dp)) {
        Text("Share")
        if (count > 0) {
            Badge(modifier = Modifier.padding(start = 6.dp), containerColor = Cyan, contentColor = MaterialTheme.colorScheme.surface) {
                Text("$count")
            }
        }
    }
}

private fun copyLink(context: Context, link: String) {
    context.getSystemService(ClipboardManager::class.java)?.setPrimaryClip(ClipData.newPlainText("Share link", link))
    Toast.makeText(context, "Link copied", Toast.LENGTH_SHORT).show()
}

private fun openUri(context: Context, uri: String, action: String) {
    runCatching { context.startActivity(Intent(action, Uri.parse(uri))) }
        .onFailure { Toast.makeText(context, "No app can open this", Toast.LENGTH_SHORT).show() }
}

/** The Share panel (H2) in a bottom sheet: reviewers, Share again, Add people, new links. */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
fun DocSharePanel(
    page: DocSharePage,
    api: DocShareApi,
    listing: DocShareListing,
    onListing: (DocShareListing) -> Unit,
    onDismiss: () -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val shares = listing.shares
    val candidates = shareAgainCandidates(shares, page.revisions, page.sha)
    var unchecked by remember { mutableStateOf(setOf<String>()) }
    var againNote by remember { mutableStateOf("") }
    val rows = remember { mutableStateListOf(ShareRecipient("", "")) }
    var note by remember { mutableStateOf("") }
    var busy by remember { mutableStateOf("") }
    var error by remember { mutableStateOf("" to "") }
    var result by remember { mutableStateOf<Pair<List<DocShare>, String>?>(null) }
    var confirming by remember { mutableStateOf<DocShare?>(null) }
    val published = page.revisions.firstOrNull { it.sha == page.sha }

    fun run(where: String, call: suspend () -> DocShareResult, done: (DocShareListing) -> Unit = {}) {
        busy = where
        error = "" to ""
        scope.launch {
            when (val answer = call()) {
                is DocShareResult.Ok -> { onListing(answer.listing); done(answer.listing) }
                is DocShareResult.Failed -> error = where to answer.message
                DocShareResult.Hidden -> error = where to "Sharing is not set up"
            }
            busy = ""
        }
    }
    fun share(where: String, recipients: List<ShareRecipient>, text: String, after: () -> Unit) =
        run(where, { api.share(page.docId, page.sha, text, recipients) }) { next ->
            result = sharedNow(next.shares, recipients) to text.trim()
            after()
        }

    @Composable
    fun Problem(where: String) {
        if (error.first == where) Text(error.second, color = Rose, style = MaterialTheme.typography.bodySmall)
    }

    @Composable
    fun Heading(text: String) {
        Text(text.uppercase(), style = MaterialTheme.typography.labelMedium, color = TextMuted, fontWeight = FontWeight.SemiBold)
    }

    ModalBottomSheet(onDismissRequest = onDismiss, sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)) {
        Column(
            Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(horizontal = 20.dp).padding(bottom = 28.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Text("Share for review", style = MaterialTheme.typography.titleLarge)
            Text(
                "Reviewers read the revision on screen" + (published?.let { ", published ${shareShortDate(it.publishedAt)}" } ?: "") +
                    ", and see newer ones only when you share again. Their reviews go to the doc's agent; replies come to you.",
                style = MaterialTheme.typography.bodySmall, color = TextSecondary,
            )

            result?.let { (people, sentNote) ->
                if (people.isNotEmpty()) Surface(color = CyanDeep, shape = RoundedCornerShape(12.dp)) {
                    Column(Modifier.fillMaxWidth().padding(12.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                        Text("Send each person their link", style = MaterialTheme.typography.titleSmall)
                        people.forEach { person ->
                            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                Text("${person.name} · ${person.email}", style = MaterialTheme.typography.bodyMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
                                Text(person.link, style = MaterialTheme.typography.labelSmall, fontFamily = FontFamily.Monospace, color = TextSecondary, maxLines = 1, overflow = TextOverflow.Ellipsis)
                                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                    OutlinedButton(onClick = { copyLink(context, person.link) }) { Text("Copy link") }
                                    Button(onClick = { openUri(context, shareMailto(person.email, page.title, sentNote, person.link), Intent.ACTION_SENDTO) }) { Text("Email") }
                                }
                            }
                        }
                        TextButton(onClick = { result = null }, modifier = Modifier.align(Alignment.End)) { Text("Done") }
                    }
                }
            }

            if (shares.isNotEmpty()) {
                HorizontalDivider(color = Border)
                Heading("Shared with ${shares.size}")
                Problem("list")
                shares.forEach { person ->
                    val retry = retrySubmission(person)
                    Surface(color = PanelElevated, shape = RoundedCornerShape(12.dp), border = BorderStroke(1.dp, Border),
                        modifier = Modifier.fillMaxWidth().alpha(if (person.active) 1f else 0.6f)) {
                        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Text(person.name, style = MaterialTheme.typography.bodyLarge, fontWeight = FontWeight.SemiBold)
                            Text(person.email, style = MaterialTheme.typography.bodySmall, color = TextMuted)
                            if (person.active) {
                                Text(
                                    "Sees revision of ${seesRevisionDate(person, page.revisions)}",
                                    style = MaterialTheme.typography.bodySmall, color = TextSecondary,
                                )
                                if (newerRevisionAvailable(person, page.revisions)) Text("Newer revision available", style = MaterialTheme.typography.bodySmall, color = Amber)
                                Text("Expires ${shareShortDate(person.expiresAt)}", style = MaterialTheme.typography.bodySmall, color = TextSecondary)
                            } else {
                                Text("Expired — share again to renew", style = MaterialTheme.typography.bodySmall, color = TextSecondary)
                            }
                            Text(lastReviewText(person.lastReview), style = MaterialTheme.typography.bodySmall, color = if (retry != null) Rose else TextSecondary)
                            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.padding(top = 4.dp)) {
                                if (retry != null) Button(onClick = { run("list", { api.retry(page.docId, person.id, retry) }) }, enabled = busy.isEmpty()) { Text("Retry") }
                                if (person.active) OutlinedButton(onClick = { openUri(context, person.link, Intent.ACTION_VIEW) }) { Text("Preview") }
                                OutlinedButton(onClick = { copyLink(context, person.link) }) { Text("Copy link") }
                                TextButton(onClick = { confirming = person }) { Text("Revoke", color = Rose) }
                            }
                        }
                    }
                }
            }

            if (candidates.isNotEmpty()) {
                HorizontalDivider(color = Border)
                Heading("Share this revision again")
                candidates.forEach { person ->
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Checkbox(checked = person.id !in unchecked, onCheckedChange = { on -> unchecked = if (on) unchecked - person.id else unchecked + person.id })
                        Text(person.name, style = MaterialTheme.typography.bodyMedium)
                        Text(
                            if (person.active) "  sees ${seesRevisionDate(person, page.revisions)}" else "  expired",
                            style = MaterialTheme.typography.bodySmall, color = TextMuted,
                        )
                    }
                }
                OutlinedTextField(value = againNote, onValueChange = { againNote = it }, label = { Text("Note for them (optional)") }, modifier = Modifier.fillMaxWidth(), minLines = 2)
                Problem("again")
                OutlinedButton(
                    onClick = {
                        val picked = candidates.filter { it.id !in unchecked }.map { ShareRecipient(it.name, it.email) }
                        if (picked.isEmpty()) error = "again" to "Pick at least one reviewer."
                        else share("again", picked, againNote) { againNote = "" }
                    },
                    enabled = busy.isEmpty(),
                    modifier = Modifier.align(Alignment.End),
                ) { Text(if (busy == "again") "Sharing…" else "Share again") }
            }

            HorizontalDivider(color = Border)
            Heading("Add people")
            rows.forEachIndexed { index, row ->
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    OutlinedTextField(value = row.name, onValueChange = { rows[index] = row.copy(name = it.take(80)) }, label = { Text("Name") }, singleLine = true, modifier = Modifier.fillMaxWidth())
                    OutlinedTextField(
                        value = row.email, onValueChange = { rows[index] = row.copy(email = it) }, label = { Text("Email") }, singleLine = true,
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Email), modifier = Modifier.fillMaxWidth(),
                    )
                    if (rows.size > 1) TextButton(onClick = { rows.removeAt(index) }, modifier = Modifier.align(Alignment.End)) { Text("Remove") }
                }
            }
            TextButton(onClick = { rows.add(ShareRecipient("", "")) }) { Text("+ Add another person") }
            OutlinedTextField(value = note, onValueChange = { note = it.take(2000) }, label = { Text("Note they see at the top (optional)") }, modifier = Modifier.fillMaxWidth(), minLines = 2)
            Problem("add")
            Button(
                onClick = {
                    recipientsFrom(rows.toList()).fold(
                        onSuccess = { recipients -> share("add", recipients, note) { rows.clear(); rows.add(ShareRecipient("", "")); note = "" } },
                        onFailure = { error = "add" to (it.message ?: "Check the names and emails.") },
                    )
                },
                enabled = busy.isEmpty(),
                modifier = Modifier.fillMaxWidth(),
            ) { Text(if (busy == "add") "Sharing…" else "Share this revision") }
        }
    }

    confirming?.let { person ->
        AlertDialog(
            onDismissRequest = { confirming = null },
            title = { Text("Revoke ${person.name}?") },
            text = { Text("${person.name}'s link stops working at once. Reviews they already sent stay.") },
            confirmButton = {
                TextButton(onClick = {
                    confirming = null
                    run("list", { api.revoke(page.docId, person.id) }) {
                        Toast.makeText(context, "${person.name} can no longer open this doc", Toast.LENGTH_SHORT).show()
                    }
                }) { Text("Revoke", color = Rose) }
            },
            dismissButton = { TextButton(onClick = { confirming = null }) { Text("Cancel") } },
        )
    }
}
