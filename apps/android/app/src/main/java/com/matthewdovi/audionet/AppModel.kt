package com.matthewdovi.audionet

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.ContextCompat
import uniffi.audionet_ffi.Account
import uniffi.audionet_ffi.AudioNetException
import uniffi.audionet_ffi.AudioUseListener
import uniffi.audionet_ffi.Client
import uniffi.audionet_ffi.Device
import uniffi.audionet_ffi.Event
import uniffi.audionet_ffi.EventListener
import uniffi.audionet_ffi.LocalAudio
import uniffi.audionet_ffi.StreamState
import java.util.concurrent.Executors
import kotlin.math.roundToInt

/** A stream this phone started. */
data class StreamRow(
    val id: String,
    /** The account (this phone's device id in it) the stream runs in. */
    val account: String,
    val title: String,
    val nodeId: String,
    val deviceName: String,
    val listening: Boolean,
    val state: String,
    /** Volume slider position (0 to 1) and mute, on this phone. */
    val volume: Float = 1f,
    val muted: Boolean = false,
)

/** What to listen to and send, per device (node id). */
data class DeviceChoices(
    val listenSource: String? = null,
    val listenOutput: String? = null,
    val sendSource: String? = null,
    val sendOutput: String? = null,
)

/**
 * Everything the screens show, and every action they take: the Android
 * counterpart of the iPhone app's model.
 *
 * The phone can be signed in to several AudioNet accounts; it is a separate
 * device in each, with its own connection (engine client). While AudioNet
 * runs and is signed in, the phone is connected to all of them
 * (OnlineService keeps it so with the screen off), visible in each or not
 * as chosen there.
 *
 * All state changes happen on the main thread: engine events arrive on
 * engine threads and are posted here; blocking engine calls (sign-in,
 * sign-out, device lists) run on a background thread.
 */
class AppModel(private val context: Context) {
    private val store = AccountStore(context)
    private val main = Handler(Looper.getMainLooper())
    private val background = Executors.newSingleThreadExecutor()

    val accounts = mutableStateListOf<Account>()
    var readingAccount by mutableStateOf(false); private set
    var online by mutableStateOf(false); private set
    /**
     * Accounts in which this phone is visible (by its device id there): the
     * account's other devices see it, and can listen to it and send to it.
     * Not visible, it is a visitor there: hidden from them and out of their
     * reach, but it still sees them, listens to them and sends to them. Each
     * account's choice is saved; new accounts start visible.
     */
    val visibleAccounts = mutableStateListOf<String>()
    val signingOut = mutableStateListOf<String>()
    val connectedAccounts = mutableStateListOf<String>()
    var signingIn by mutableStateOf(false); private set
    var signInProblem by mutableStateOf<String?>(null)
    /** Each account's devices (by this phone's device id there). */
    val devicesByAccount = mutableStateMapOf<String, List<Device>>()
    val devicesLoaded = mutableStateListOf<String>()
    var local by mutableStateOf(LocalAudio(emptyList(), emptyList())); private set
    val streams = mutableStateListOf<StreamRow>()
    val log = mutableStateListOf<String>()
    /** The latest message worth speaking; the screen shows it in a live region. */
    var announcement by mutableStateOf("")
    val diagnostics = mutableStateMapOf<String, String>()
    val choices = mutableStateMapOf<String, DeviceChoices>()
    val expanded = mutableStateListOf<String>()
    /** Streams on this phone, including those other devices started. */
    var engineStreams by mutableStateOf(0); private set

    var showMeasurements by mutableStateOf(store.settings.getBoolean("showMeasurements", false))
        private set

    /**
     * The microphone this phone records from (an id from the engine's list),
     * or null for Android's choice. It applies to everything the phone's
     * "Microphone" source sends, and switches a stream running now. Saved
     * choices from 1.2.4 were source ids ("input:..."): the device id is the
     * same after the prefix.
     */
    var microphone by mutableStateOf(store.settings.getString("microphone", null)?.removePrefix("input:"))
        private set

    /** The phone's microphones, by what they are ("Built-in microphone (bottom)"). */
    var microphones by mutableStateOf(listOf<uniffi.audionet_ffi.MicrophoneChoice>())
        private set

    private val clients = mutableMapOf<String, Client>()
    private val generations = mutableMapOf<String, Int>()

    val signedIn: Boolean get() = accounts.isNotEmpty()
    val connected: Boolean get() = online && accounts.isNotEmpty() && accounts.all { connectedAccounts.contains(it.nodeId) }
    val devices: List<Device> get() = accounts.flatMap { devicesByAccount[it.nodeId].orEmpty() }

    val accountList: String
        get() = accounts.joinToString(" and ") { it.accountName }

    val defaultServer: String
        get() = accounts.firstOrNull()?.serverUrl ?: BuildConfig.DEFAULT_SERVER

    /** This phone's name as the person set it (Settings, About phone), else its model. */
    val phoneName: String
        get() = Settings.Global.getString(context.contentResolver, Settings.Global.DEVICE_NAME)
            ?.takeIf { it.isNotBlank() } ?: Build.MODEL

    init {
        uniffi.audionet_ffi.setShowMeasurements(showMeasurements)
        uniffi.audionet_ffi.chooseMicrophone(microphone)
        // A headset plugged in or removed changes the microphones.
        context.getSystemService(AudioManager::class.java)?.registerAudioDeviceCallback(object : AudioDeviceCallback() {
            override fun onAudioDevicesAdded(added: Array<out AudioDeviceInfo>) = refreshLocalAudio()
            override fun onAudioDevicesRemoved(removed: Array<out AudioDeviceInfo>) = refreshLocalAudio()
        }, main)
        if (!store.hasStoredAccount) {
            note("To add this phone, sign in with your AudioNet account name and password.")
        } else {
            readingAccount = true
            background.execute {
                val (read, problem) = store.loadAll()
                main.post { accountsRead(read, problem) }
            }
        }
    }

    private fun accountsRead(read: List<Account>, problem: String?) {
        readingAccount = false
        accounts.clear()
        accounts.addAll(read)
        problem?.let { announce(it) }
        if (read.isEmpty()) {
            if (problem == null) note("To add this phone, sign in with your AudioNet account name and password.")
            return
        }
        note("Welcome back. This phone is signed in to $accountList.")
        connectAll()
    }

    // MARK: Log and announcements

    fun note(text: String) {
        log.add(text)
        if (log.size > 300) log.removeRange(0, log.size - 300)
    }

    /** Writes to the log and has TalkBack say it (through the live region). */
    fun announce(text: String) {
        note(text)
        announcement = text
    }

    /**
     * Has TalkBack say it without logging it (a volume step). A zero-width
     * space alternates so the same words twice in a row are said again.
     */
    fun say(text: String) {
        announcement = if (announcement == text) "$text\u200B" else text
    }

    fun reportSignInProblem(text: String) {
        signInProblem = text
        announce(text)
    }

    fun changeShowMeasurements(on: Boolean) {
        showMeasurements = on
        store.settings.edit().putBoolean("showMeasurements", on).apply()
        uniffi.audionet_ffi.setShowMeasurements(on)
    }

    // MARK: Accounts

    /** Adds this phone to an account; `done` gets true once signed in. */
    fun signIn(server: String, username: String, password: String, deviceName: String, done: (Boolean) -> Unit = {}) {
        if (signingIn) return
        val wanted = Account(server, "", "", deviceName, username)
        accounts.firstOrNull { it.sameAccount(wanted) }?.let {
            reportSignInProblem("This phone is already signed in to ${it.accountName}.")
            return
        }
        signingIn = true
        signInProblem = null
        announce("Signing in.")
        background.execute {
            val result = runCatching { uniffi.audionet_ffi.signIn(server, username, password, deviceName) }
            main.post {
                signingIn = false
                result.onSuccess { account ->
                    accounts.add(account)
                    store.saveAll(accounts)?.let { announce(it) }
                    announce("Signed in as \"${account.deviceName}\" to ${account.accountName}. This phone is visible there: your other devices see it, and can listen to it and send to it.")
                    connectAll()
                    connect(account)
                    done(true)
                }.onFailure { e ->
                    val text = "Signing in failed: ${describe(e)}" +
                        if (describe(e).contains("password is incorrect")) " If you forgot the password, choose Forgot Password." else ""
                    reportSignInProblem(text)
                    done(false)
                }
            }
        }
    }

    /**
     * Signs this phone out of one account: its connection stops, then the
     * server removes this phone's device from the account. If the server
     * cannot be reached, it says so and stays signed in there.
     */
    fun signOut(account: Account) {
        val id = account.nodeId
        if (signingOut.contains(id)) return
        signingOut.add(id)
        disconnect(id)
        announce("Signing out of ${account.accountName}.")
        background.execute {
            val result = runCatching { uniffi.audionet_ffi.removeDevice(account) }
            main.post {
                signingOut.remove(id)
                result.onSuccess {
                    accounts.removeAll { it.nodeId == id }
                    visibleAccounts.remove(id)
                    store.settings.edit().remove("visible-$id").remove("sharing-$id").apply()
                    store.saveAll(accounts)?.let { announce(it) }
                    if (accounts.isEmpty()) disconnectAll()
                    announce("Signed out of ${account.accountName}: this phone was removed from that account.")
                }.onFailure { e ->
                    connect(account)
                    announce("Could not sign out of ${account.accountName}: ${describe(e)} This phone is still signed in there.")
                }
            }
        }
    }

    // MARK: Connections

    /** Connects every account: while AudioNet runs, this phone is connected to all of them. */
    fun connectAll() {
        if (accounts.isEmpty() || online) return
        uniffi.audionet_ffi.setAudioUseListener(audioUse)
        online = true
        OnlineService.update(context, this)
        accounts.toList().forEach { connect(it) }
        refreshLocalAudio()
    }

    private fun connect(account: Account) {
        val id = account.nodeId
        if (clients.containsKey(id)) return
        val generation = (generations[id] ?: 0) + 1
        generations[id] = generation
        val listener = object : EventListener {
            override fun onEvent(event: Event) {
                main.post { if (generations[id] == generation) handle(event, id) }
            }
        }
        val client = Client(account, listener)
        // Visible unless turned off (the sharing choice of versions before
        // 1.3 is not carried over: every account starts visible).
        val visible = store.settings.getBoolean("visible-$id", true)
        client.setVisible(visible)
        client.setAllowControl(allowControl)
        if (visible) { if (!visibleAccounts.contains(id)) visibleAccounts.add(id) } else visibleAccounts.remove(id)
        clients[id] = client
        client.start()
    }

    private fun disconnect(id: String) {
        generations[id] = (generations[id] ?: 0) + 1
        connectedAccounts.remove(id)
        devicesByAccount.remove(id)
        devicesLoaded.remove(id)
        streams.filter { it.account == id }.forEach { diagnostics.remove(it.id) }
        streams.removeAll { it.account == id }
        clients.remove(id)?.let { c -> background.execute { c.stop(); c.close() } }
    }

    private fun disconnectAll() {
        if (!online) return
        clients.keys.toList().forEach { disconnect(it) }
        clearOnlineState()
    }

    private fun clearOnlineState() {
        online = false
        visibleAccounts.clear()
        connectedAccounts.clear()
        streams.clear()
        devicesByAccount.clear()
        devicesLoaded.clear()
        expanded.clear()
        diagnostics.clear()
        OnlineService.update(context, this)
    }

    fun refreshLocalAudio() {
        background.execute {
            val audio = runCatching { uniffi.audionet_ffi.localAudio() }.getOrElse { LocalAudio(emptyList(), emptyList()) }
            val mics = runCatching { uniffi.audionet_ffi.microphones() }.getOrElse { emptyList() }
            main.post {
                local = audio
                microphones = mics
                devices.forEach { fillChoices(it) }
            }
        }
    }

    val microphoneAllowed: Boolean
        get() = ContextCompat.checkSelfPermission(context, Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED

    /** The microphone shown as chosen: null (Phone default) while the chosen one is not connected. */
    val chosenMicrophone: String? get() = microphone?.takeIf { id -> microphones.any { it.id == id } }

    fun chooseMicrophone(id: String?) {
        microphone = id
        store.settings.edit().putString("microphone", id).apply()
        uniffi.audionet_ffi.chooseMicrophone(id)
        val name = microphones.firstOrNull { it.id == id }?.name ?: "Phone default"
        announce("Microphone: $name.")
    }

    // MARK: Devices

    fun accountOf(d: Device): String? =
        devicesByAccount.entries.firstOrNull { (_, list) -> list.any { it.nodeId == d.nodeId } }?.key

    /** Keeps a device's choices valid: its default sound and output, and this phone's output and microphone. */
    fun fillChoices(d: Device) {
        var c = choices[d.nodeId] ?: DeviceChoices()
        if (d.sources.none { it.id == c.listenSource }) c = c.copy(listenSource = (d.sources.firstOrNull { it.isDefault } ?: d.sources.firstOrNull())?.id)
        if (d.outputs.none { it.id == c.sendOutput }) c = c.copy(sendOutput = (d.outputs.firstOrNull { it.isDefault } ?: d.outputs.firstOrNull())?.id)
        if (local.outputs.none { it.id == c.listenOutput }) c = c.copy(listenOutput = (local.outputs.firstOrNull { it.isDefault } ?: local.outputs.firstOrNull())?.id)
        choices[d.nodeId] = c
    }

    fun choose(nodeId: String, change: (DeviceChoices) -> DeviceChoices) {
        choices[nodeId] = change(choices[nodeId] ?: DeviceChoices())
    }

    fun toggleExpanded(nodeId: String) {
        if (expanded.contains(nodeId)) expanded.remove(nodeId) else expanded.add(nodeId)
    }

    fun listen(d: Device) {
        val (account, client) = connection(d) ?: return
        fillChoices(d)
        val ch = choices[d.nodeId] ?: DeviceChoices()
        val s = d.sources.firstOrNull { it.id == ch.listenSource } ?: return announce("Choose the sound to listen to.")
        val o = local.outputs.firstOrNull { it.id == ch.listenOutput } ?: return announce("This phone has no output to play on.")
        start(account, "Listening to ${s.name} on ${d.name}", d, listening = true) { client.listen(d.nodeId, s.id, o.id) }
    }

    fun send(d: Device) {
        val (account, client) = connection(d) ?: return
        if (!microphoneAllowed) return announce("Microphone access is off for AudioNet. Allow it when asked, or in Settings, Apps, AudioNet, Permissions.")
        fillChoices(d)
        val ch = choices[d.nodeId] ?: DeviceChoices()
        // The one "Microphone" source: it records from the chosen microphone.
        val mic = local.sources.firstOrNull { it.isInput } ?: return announce("This phone's microphone is not available.")
        val o = d.outputs.firstOrNull { it.id == ch.sendOutput } ?: return announce("Choose where it should play.")
        start(account, "Sending this phone's microphone to ${o.name} on ${d.name}", d, listening = false) { client.send(d.nodeId, mic.id, o.id) }
    }

    private fun connection(d: Device): Pair<String, Client>? {
        val account = accountOf(d) ?: run { announce("${d.name} is no longer visible."); return null }
        val client = clients[account] ?: run { announce("Not connected to ${name(account)} yet. Try again in a moment."); return null }
        return account to client
    }

    private fun start(account: String, title: String, d: Device, listening: Boolean, begin: () -> String) {
        try {
            val id = begin()
            streams.add(StreamRow(id, account, title, d.nodeId, d.name, listening, "starting"))
            announce("Starting: $title.")
        } catch (e: Exception) {
            announce("Could not start: ${describe(e)}")
        }
    }

    // MARK: Device control

    /** Whether the account's other devices may change this phone's volumes (on unless turned off). */
    var allowControl by mutableStateOf(store.settings.getBoolean("allowControl", true)); private set

    fun changeAllowControl(on: Boolean) {
        allowControl = on
        store.settings.edit().putBoolean("allowControl", on).apply()
        clients.values.forEach { it.setAllowControl(on) }
        announce(if (on) "Your other devices can now change this phone's volumes."
                 else "Your other devices can no longer change this phone's volumes.")
    }

    /** The device whose sound settings are open (account, device id). */
    var soundSettingsOf by mutableStateOf<Pair<String, String>?>(null)

    fun openSoundSettings(d: Device) {
        soundSettingsOf = (accountOf(d) ?: return) to d.nodeId
    }

    /** The open device as listed now (null once it is gone). */
    fun soundSettingsDevice(): Device? = soundSettingsOf?.let { (a, n) -> devicesByAccount[a]?.firstOrNull { it.nodeId == n } }

    /** Asks the open device to change one of its sound settings. */
    fun changeSound(change: uniffi.audionet_ffi.SoundChange) {
        val (account, node) = soundSettingsOf ?: return
        try {
            clients[account]?.control(node, change)
        } catch (e: Exception) {
            announce("The change couldn't be sent: ${describe(e)}")
        }
    }

    // MARK: Visibility and streams

    fun isVisible(account: String) = visibleAccounts.contains(account)

    /**
     * Makes this phone visible in one account or hides it, and saves the
     * choice. Hiding ends the streams other devices have with it; the ones
     * it started go on.
     */
    fun setVisible(account: String, on: Boolean) {
        if (accounts.none { it.nodeId == account }) return
        store.settings.edit().putBoolean("visible-$account", on).apply()
        if (on) { if (!visibleAccounts.contains(account)) visibleAccounts.add(account) } else visibleAccounts.remove(account)
        clients[account]?.setVisible(on)
        announce(if (on) "This phone is visible in ${name(account)}: your other devices there see it, and can listen to it and send to it."
                 else "This phone is no longer visible in ${name(account)}: your other devices there cannot see it or reach it. It can still listen to them and send to them.")
        OnlineService.update(context, this)
    }

    fun stopStream(row: StreamRow) {
        clients[row.account]?.stopStream(row.id)
    }

    fun setVolume(id: String, volume: Float? = null, muted: Boolean? = null) {
        val i = streams.indexOfFirst { it.id == id }
        if (i < 0) return
        val row = streams[i].copy(volume = volume ?: streams[i].volume, muted = muted ?: streams[i].muted)
        streams[i] = row
        clients[row.account]?.setStreamVolume(id, row.volume, row.muted)
    }

    /** The volume one 5-percent step up or down (TalkBack's actions), on the 5-percent grid; null at the end of the range. */
    fun volumeStep(id: String, up: Boolean): Int? {
        val row = streams.firstOrNull { it.id == id } ?: return null
        val now = (row.volume * 100).roundToInt()
        val next = if (up) (now / 5 + 1) * 5 else ((now + 4) / 5 - 1) * 5
        return next.takeIf { it in 0..100 && it != now }
    }

    /** Steps a stream's volume by 5 percent and says it ("Volume 95%"), without logging it. */
    fun stepVolume(id: String, up: Boolean) {
        val next = volumeStep(id, up) ?: return
        setVolume(id, volume = next / 100f)
        say("Volume $next%")
    }

    /** Mutes or unmutes a stream and says which (not logged). */
    fun toggleMute(id: String) {
        val row = streams.firstOrNull { it.id == id } ?: return
        setVolume(id, muted = !row.muted)
        say(if (row.muted) "Unmuted" else "Muted")
    }

    /** A stream's volume in words: "80 percent", "80 percent, muted". */
    fun volumeText(row: StreamRow): String {
        val percent = (row.volume * 100).roundToInt()
        return if (row.muted) "$percent percent, muted" else "$percent percent"
    }

    fun name(account: String): String = accounts.firstOrNull { it.nodeId == account }?.accountName ?: "an account"

    // MARK: Engine events

    private fun handle(event: Event, account: String) {
        when (event) {
            is Event.Connected -> {
                if (!connectedAccounts.contains(account)) connectedAccounts.add(account)
                val how = if (isVisible(account)) "visible to your other devices" else "not visible to your other devices"
                // Logged, not announced: connections come in bursts (at launch,
                // and when a server restarts), which TalkBack can stumble on.
                note(if (accounts.size > 1) "Connected to ${name(account)}, $how." else "Connected, $how.")
                refreshLocalAudio()
            }
            is Event.Disconnected -> {
                connectedAccounts.remove(account)
                note("Disconnected from ${name(account)}: ${event.reason}. Reconnecting.")
            }
            is Event.Status -> note(event.text)
            is Event.Devices -> {
                devicesByAccount[account] = event.devices.sortedWith(byName)
                if (!devicesLoaded.contains(account)) devicesLoaded.add(account)
                event.devices.forEach { fillChoices(it) }
                expanded.retainAll(devices.map { it.nodeId }.toSet())
            }
            is Event.DeviceChanged -> {
                val list = devicesByAccount[account].orEmpty().toMutableList()
                val i = list.indexOfFirst { it.nodeId == event.device.nodeId }
                if (i >= 0) {
                    list[i] = event.device
                } else {
                    list.add(event.device)
                    note("${event.device.name} is now visible.")
                }
                devicesByAccount[account] = list.sortedWith(byName)
                fillChoices(event.device)
            }
            is Event.DeviceGone -> {
                val list = devicesByAccount[account].orEmpty().toMutableList()
                val i = list.indexOfFirst { it.nodeId == event.nodeId }
                if (i >= 0) {
                    val gone = list.removeAt(i)
                    devicesByAccount[account] = list
                    expanded.remove(event.nodeId)
                    note("${gone.name} is no longer visible.")
                }
            }
            is Event.Stream -> {
                val i = streams.indexOfFirst { it.id == event.sessionId }
                if (i < 0) return
                val text = if (event.state == StreamState.ACTIVE) "connected" else event.detail.trim('.').lowercase()
                val first = event.state == StreamState.ACTIVE && streams[i].state != "connected"
                streams[i] = streams[i].copy(state = text)
                if (first) announce("${streams[i].title}: connected.")
                if (event.detail.startsWith("Warning:")) announce("${streams[i].title}: ${event.detail}")
            }
            is Event.StreamEnded -> {
                val i = streams.indexOfFirst { it.id == event.sessionId }
                if (i >= 0) {
                    val row = streams.removeAt(i)
                    diagnostics.remove(row.id)
                    announce("Stopped: ${row.title}. ${event.reason}")
                }
            }
            is Event.Diagnostics -> {
                if (streams.any { it.id == event.sessionId }) diagnostics[event.sessionId] = event.text
            }
            is Event.ServerProblem -> announce(event.message)
            // A change to another device's sound settings: its new state
            // comes as DeviceChanged; a refusal is said.
            is Event.ControlResult -> event.error?.let { announce(it); note(it) }
            is Event.Stopped -> {
                clients.remove(account)
                disconnect(account)
                event.error?.let { announce("AudioNet stopped in ${name(account)}: $it") }
                if (clients.isEmpty() && online) clearOnlineState()
            }
        }
        OnlineService.update(context, this)
    }

    /** The engine's stream counts: the notification and the wake locks follow them. */
    private val audioUse = object : AudioUseListener {
        override fun audioInUse(streams: UInt, microphones: UInt) {
            main.post {
                engineStreams = streams.toInt()
                OnlineService.streamsChanged(context, streams.toInt(), microphones.toInt())
                OnlineService.update(context, this@AppModel)
            }
        }
    }

    companion object {
        @Volatile private var instance: AppModel? = null

        fun get(context: Context): AppModel =
            instance ?: synchronized(this) {
                instance ?: AppModel(context.applicationContext).also { instance = it }
            }
    }
}

/** Alphabetical, whatever the case, as every device list is shown (two devices with one name keep a fixed order). */
private val byName = compareBy<Device, String>(String.CASE_INSENSITIVE_ORDER) { it.name }.thenBy { it.nodeId }

/** An error in words. */
fun describe(e: Throwable): String = when (e) {
    is AudioNetException.Failed -> e.message ?: "unknown error"
    else -> e.message ?: e.javaClass.simpleName
}
