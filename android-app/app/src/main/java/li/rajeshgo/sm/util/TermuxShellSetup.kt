package li.rajeshgo.sm.util

import li.rajeshgo.sm.data.model.PlainTerminalRoute
import java.nio.ByteBuffer
import java.util.Base64

private const val HYBRID = "ssh-mldsa44-ed25519"
private const val IDENTITY = "~/.ssh/sm_mldsa44_ed25519"

private fun serverKey(route: PlainTerminalRoute): String {
    require(route.sshUser.matches(Regex("[A-Za-z_][A-Za-z0-9_.-]*"))) { "Invalid SSH user" }
    require(route.sshPort in 1..65535) { "Invalid SSH port" }
    val key = route.sshHostKey ?: error("The server needs a hybrid SSH host key. Your current setup is unchanged.")
    return termuxPublicKey(key)
}

/** Prepare only the dedicated key. Register it before replacing either SSH route. */
fun termuxPrepareKeyScript(route: PlainTerminalRoute): String {
    serverKey(route)
    return """
        set -eu
        command -v ssh-keygen >/dev/null && command -v cloudflared >/dev/null &&
          ssh -Q key | grep -qx 'ssh-mldsa44-ed25519' &&
          ssh -Q kex | grep -qx 'mlkem768x25519-sha256' || {
          echo 'Update OpenSSH and cloudflared in Termux with pkg install openssh cloudflared. This setup requires hybrid SSH.' >&2; exit 1;
        }
        umask 077
        mkdir -p ~/.ssh
        chmod 700 ~/.ssh
        if [ ! -e $IDENTITY ]; then
          ssh-keygen -q -t mldsa44-ed25519 -N '' -f $IDENTITY -C sm-termux </dev/null
        fi
        ssh-keygen -y -P '' -f $IDENTITY
    """.trimIndent()
}

/** Use the host identity from the authenticated route for both the LAN and tunnel. */
fun termuxShellSetupScript(route: PlainTerminalRoute, enrolled: String): String {
    val hostKey = serverKey(route)
    val publicKey = termuxPublicKey(enrolled)
    return """
        set -eu
        umask 077
        current=${'$'}(ssh-keygen -y -P '' -f $IDENTITY)
        read -r scheme data rest <<< "${'$'}current"
        [ "${'$'}scheme ${'$'}data" = '$publicKey' ] || {
          echo 'The Termux SSH key changed during setup. Retry setup.' >&2; exit 1;
        }
        [ ! -L ~/.ssh/config ] || { echo 'SSH config is a symbolic link. Original kept.' >&2; exit 1; }
        tmp=${'$'}(mktemp ~/.ssh/sm-config.XXXXXX)
        pin=${'$'}(mktemp ~/.ssh/sm-host.XXXXXX)
        trap 'rm -f "${'$'}tmp" "${'$'}pin"' EXIT
        printf '%s\n' 'sm-studio-hybrid $hostKey' > "${'$'}pin"
        cat > "${'$'}tmp" <<'SM_HOSTS'
        # BEGIN SM SHELLS
        Host studio-lan studio-lan.rajeshgo.li studio-away
          User ${route.sshUser}
          IdentityFile $IDENTITY
          IdentitiesOnly yes
          IdentityAgent none
          KexAlgorithms mlkem768x25519-sha256
          HostKeyAlgorithms $HYBRID
          PubkeyAcceptedAlgorithms $HYBRID
          HostKeyAlias sm-studio-hybrid
          UserKnownHostsFile ~/.ssh/sm_studio_known_hosts
          StrictHostKeyChecking yes
          UpdateHostKeys no
          PasswordAuthentication no
          KbdInteractiveAuthentication no
        Host studio-lan studio-lan.rajeshgo.li
          HostName studio-lan.rajeshgo.li
          Port ${route.sshPort}
        Host studio-away
          HostName studio-ssh.rajeshgo.li
          ProxyCommand /data/data/com.termux/files/usr/bin/cloudflared access ssh --hostname %h
        Host *
        # END SM SHELLS
        SM_HOSTS
        if [ -f ~/.ssh/config ]; then
          awk '/^# BEGIN SM SHELLS${'$'}/ {if (skip) exit 1; skip=1; next}
               /^# END SM SHELLS${'$'}/ {if (!skip) exit 1; skip=0; next}
               !skip; END {if (skip) exit 1}' ~/.ssh/config >> "${'$'}tmp"
        fi
        chmod 600 "${'$'}tmp" "${'$'}pin"
        mv "${'$'}pin" ~/.ssh/sm_studio_known_hosts
        mv "${'$'}tmp" ~/.ssh/config
    """.trimIndent()
}

fun termuxFingerprint(publicKey: String): String {
    val wire = Base64.getDecoder().decode(termuxPublicKey(publicKey).substringAfter(' '))
    val digest = java.security.MessageDigest.getInstance("SHA-256").digest(wire)
    return "SHA256:" + Base64.getEncoder().withoutPadding().encodeToString(digest)
}

fun termuxPublicKey(stdout: String): String {
    val key = stdout.trim()
    require(key.matches(Regex("$HYBRID [A-Za-z0-9+/]+={0,2}( [^\\r\\n]+)?"))) {
        "Expected a single hybrid SSH public key"
    }
    val encoded = key.split(' ')[1]
    val bytes = Base64.getDecoder().decode(encoded)
    val wire = ByteBuffer.wrap(bytes)
    require(bytes.size == 8 + HYBRID.length + 1344 &&
        wire.int == HYBRID.length &&
        ByteArray(HYBRID.length).also { wire.get(it) }.contentEquals(HYBRID.toByteArray()) &&
        wire.int == 1344) { "Malformed hybrid SSH public key" }
    return "$HYBRID $encoded"
}
