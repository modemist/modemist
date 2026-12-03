package app.modemist

import android.app.Activity
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.hardware.usb.UsbDevice
import android.hardware.usb.UsbDeviceConnection
import android.hardware.usb.UsbManager
import android.os.Build
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin

@InvokeArg
class OpenArgs {
    var name: String = ""
}

/**
 * Lists cellular modules on USB, asks the user for access and opens one.
 * Only the file descriptor goes back to Rust (nusb claims the AT interface
 * itself), so this side must NOT call claimInterface. Connections stay open
 * until the device goes away.
 */
@TauriPlugin
class UsbPlugin(private val activity: Activity) : Plugin(activity) {
    // Same list as modemist-host's usb::VENDORS.
    private val vendors = setOf(
        0x2c7c, 0x2cb7, 0x2ca3, 0x1508, 0x1e0e, 0x1bc7, 0x1199, 0x05c6, 0x12d1, 0x19d2, 0x2dee, 0x1782
    )
    private val action = "app.modemist.USB_PERMISSION"
    private val open = HashMap<String, UsbDeviceConnection>()

    private fun manager() = activity.getSystemService(Context.USB_SERVICE) as UsbManager

    @Command
    fun listModules(invoke: Invoke) {
        val list = JSArray()
        val present = HashSet<String>()
        for (d in manager().deviceList.values) {
            if (d.vendorId !in vendors) continue
            present.add(d.deviceName)
            list.put(
                JSObject().put("name", d.deviceName).put("vid", d.vendorId).put("pid", d.productId)
                    .put("product", d.productName ?: "")
            )
        }
        // Forget connections of devices that are gone (restarted, unplugged).
        open.keys.filter { it !in present }.forEach { open.remove(it)?.close() }
        invoke.resolve(JSObject().put("modules", list))
    }

    @Command
    fun openModule(invoke: Invoke) {
        val args = invoke.parseArgs(OpenArgs::class.java)
        val mgr = manager()
        val dev = mgr.deviceList[args.name] ?: return invoke.reject("module gone: ${args.name}")
        if (mgr.hasPermission(dev)) return finish(invoke, mgr, dev)
        val receiver = object : BroadcastReceiver() {
            override fun onReceive(c: Context, i: Intent) {
                activity.unregisterReceiver(this)
                if (i.getBooleanExtra(UsbManager.EXTRA_PERMISSION_GRANTED, false)) finish(invoke, mgr, dev)
                else invoke.reject("USB access was not allowed")
            }
        }
        val filter = IntentFilter(action)
        if (Build.VERSION.SDK_INT >= 33) {
            activity.registerReceiver(receiver, filter, Context.RECEIVER_NOT_EXPORTED)
        } else {
            @Suppress("UnspecifiedRegisterReceiverFlag")
            activity.registerReceiver(receiver, filter)
        }
        val flags = if (Build.VERSION.SDK_INT >= 31) PendingIntent.FLAG_MUTABLE else 0
        val pi = PendingIntent.getBroadcast(activity, 0, Intent(action).setPackage(activity.packageName), flags)
        mgr.requestPermission(dev, pi)
    }

    private fun finish(invoke: Invoke, mgr: UsbManager, dev: UsbDevice) {
        open.remove(dev.deviceName)?.close()
        val c = mgr.openDevice(dev) ?: return invoke.reject("cannot open the USB device")
        open[dev.deviceName] = c
        invoke.resolve(JSObject().put("fd", c.fileDescriptor))
    }
}
