//go:build darwin && cgo

package media

/*
#cgo LDFLAGS: -framework CoreAudio -framework AudioToolbox -framework CoreFoundation
#include <CoreAudio/CoreAudio.h>
#include <AudioToolbox/AudioToolbox.h>
#include <CoreFoundation/CoreFoundation.h>
#include <stdlib.h>
#include <string.h>

// ---- listing devices

static int mq_device_count(void) {
	AudioObjectPropertyAddress a = {kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
	UInt32 size = 0;
	if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &a, 0, NULL, &size) != noErr) return -1;
	return (int)(size / sizeof(AudioObjectID));
}

static int mq_devices(AudioObjectID *ids, int n) {
	AudioObjectPropertyAddress a = {kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
	UInt32 size = (UInt32)(n * sizeof(AudioObjectID));
	if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &a, 0, NULL, &size, ids) != noErr) return -1;
	return (int)(size / sizeof(AudioObjectID));
}

// mq_string copies a CFString property into buf ("" when missing).
static void mq_string(AudioObjectID dev, AudioObjectPropertySelector sel, char *buf, int len) {
	AudioObjectPropertyAddress a = {sel, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
	CFStringRef s = NULL;
	UInt32 size = sizeof(s);
	buf[0] = 0;
	if (AudioObjectGetPropertyData(dev, &a, 0, NULL, &size, &s) != noErr || s == NULL) return;
	CFStringGetCString(s, buf, len, kCFStringEncodingUTF8);
	CFRelease(s);
}

static int mq_channels(AudioObjectID dev, int input) {
	AudioObjectPropertyAddress a = {kAudioDevicePropertyStreamConfiguration,
		input ? kAudioObjectPropertyScopeInput : kAudioObjectPropertyScopeOutput, kAudioObjectPropertyElementMain};
	UInt32 size = 0;
	if (AudioObjectGetPropertyDataSize(dev, &a, 0, NULL, &size) != noErr || size == 0) return 0;
	AudioBufferList *bl = (AudioBufferList *)malloc(size);
	int n = 0;
	if (AudioObjectGetPropertyData(dev, &a, 0, NULL, &size, bl) == noErr) {
		for (UInt32 i = 0; i < bl->mNumberBuffers; i++) n += (int)bl->mBuffers[i].mNumberChannels;
	}
	free(bl);
	return n;
}

static UInt32 mq_transport(AudioObjectID dev) {
	AudioObjectPropertyAddress a = {kAudioDevicePropertyTransportType, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
	UInt32 t = 0, size = sizeof(t);
	AudioObjectGetPropertyData(dev, &a, 0, NULL, &size, &t);
	return t;
}

static int mq_is_usb(AudioObjectID dev) { return mq_transport(dev) == kAudioDeviceTransportTypeUSB; }

// ---- queues: 8 kHz mono signed 16-bit, 20 ms buffers

extern void goCaptured(uintptr_t h, void *data, int bytes);
extern void goFill(uintptr_t h, void *data, int bytes);

static void mq_in_cb(void *ud, AudioQueueRef q, AudioQueueBufferRef b, const AudioTimeStamp *t, UInt32 n, const AudioStreamPacketDescription *d) {
	if (b->mAudioDataByteSize > 0) goCaptured((uintptr_t)ud, b->mAudioData, (int)b->mAudioDataByteSize);
	AudioQueueEnqueueBuffer(q, b, 0, NULL);
}

static void mq_out_cb(void *ud, AudioQueueRef q, AudioQueueBufferRef b) {
	goFill((uintptr_t)ud, b->mAudioData, (int)b->mAudioDataBytesCapacity);
	b->mAudioDataByteSize = b->mAudioDataBytesCapacity;
	AudioQueueEnqueueBuffer(q, b, 0, NULL);
}

static AudioStreamBasicDescription mq_format(void) {
	AudioStreamBasicDescription f;
	memset(&f, 0, sizeof(f));
	f.mSampleRate = 8000;
	f.mFormatID = kAudioFormatLinearPCM;
	f.mFormatFlags = kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked;
	f.mBitsPerChannel = 16;
	f.mChannelsPerFrame = 1;
	f.mBytesPerFrame = 2;
	f.mFramesPerPacket = 1;
	f.mBytesPerPacket = 2;
	return f;
}

static OSStatus mq_set_device(AudioQueueRef q, const char *uid) {
	CFStringRef s = CFStringCreateWithCString(NULL, uid, kCFStringEncodingUTF8);
	OSStatus st = AudioQueueSetProperty(q, kAudioQueueProperty_CurrentDevice, &s, sizeof(s));
	CFRelease(s);
	return st;
}

// mq_open starts capture and playback on the device; returns 0 or an OSStatus.
static OSStatus mq_open(const char *uid, uintptr_t h, AudioQueueRef *in, AudioQueueRef *out) {
	AudioStreamBasicDescription f = mq_format();
	OSStatus st;
	*in = NULL; *out = NULL;
	if ((st = AudioQueueNewInput(&f, mq_in_cb, (void *)h, NULL, NULL, 0, in)) != noErr) return st;
	if ((st = mq_set_device(*in, uid)) != noErr) goto fail;
	if ((st = AudioQueueNewOutput(&f, mq_out_cb, (void *)h, NULL, NULL, 0, out)) != noErr) goto fail;
	if ((st = mq_set_device(*out, uid)) != noErr) goto fail;
	for (int i = 0; i < 3; i++) {
		AudioQueueBufferRef b;
		if ((st = AudioQueueAllocateBuffer(*in, 320, &b)) != noErr) goto fail;
		AudioQueueEnqueueBuffer(*in, b, 0, NULL);
		if ((st = AudioQueueAllocateBuffer(*out, 320, &b)) != noErr) goto fail;
		memset(b->mAudioData, 0, 320);
		b->mAudioDataByteSize = 320;
		AudioQueueEnqueueBuffer(*out, b, 0, NULL);
	}
	if ((st = AudioQueueStart(*in, NULL)) != noErr) goto fail;
	if ((st = AudioQueueStart(*out, NULL)) != noErr) goto fail;
	return noErr;
fail:
	if (*in) AudioQueueDispose(*in, true);
	if (*out) AudioQueueDispose(*out, true);
	*in = NULL; *out = NULL;
	return st;
}

static void mq_close(AudioQueueRef in, AudioQueueRef out) {
	if (in) { AudioQueueStop(in, true); AudioQueueDispose(in, true); }
	if (out) { AudioQueueStop(out, true); AudioQueueDispose(out, true); }
}
*/
import "C"

import (
	"fmt"
	"runtime/cgo"
	"sync"
	"unsafe"
)

// Cards lists this computer's sound cards (CoreAudio).
func Cards() ([]Card, error) {
	n := int(C.mq_device_count())
	if n < 0 {
		return nil, fmt.Errorf("CoreAudio: cannot list devices")
	}
	if n == 0 {
		return nil, nil
	}
	ids := make([]C.AudioObjectID, n)
	n = int(C.mq_devices(&ids[0], C.int(n)))
	if n < 0 {
		return nil, fmt.Errorf("CoreAudio: cannot list devices")
	}
	buf := (*C.char)(C.malloc(512))
	defer C.free(unsafe.Pointer(buf))
	str := func(dev C.AudioObjectID, sel C.AudioObjectPropertySelector) string {
		C.mq_string(dev, sel, buf, 512)
		return C.GoString(buf)
	}
	var out []Card
	for _, id := range ids[:n] {
		c := Card{
			ID:      str(id, C.kAudioDevicePropertyDeviceUID),
			Name:    str(id, C.kAudioObjectPropertyName),
			Model:   str(id, C.kAudioDevicePropertyModelUID),
			Inputs:  int(C.mq_channels(id, 1)),
			Outputs: int(C.mq_channels(id, 0)),
			USB:     C.mq_is_usb(id) != 0,
		}
		if c.USB {
			c.VID, c.PID, _ = usbIDs(c.Model)
		}
		out = append(out, c)
	}
	return out, nil
}

// darwinCard ties the queues' callbacks to an endpoint.
type darwinCard struct {
	*cardEndpoint
	mu      sync.Mutex // capture callbacks come one at a time; this guards pending
	pending []int16
}

//export goCaptured
func goCaptured(h C.uintptr_t, data unsafe.Pointer, bytes C.int) {
	d, ok := cgo.Handle(h).Value().(*darwinCard)
	if !ok || bytes <= 0 {
		return
	}
	samples := unsafe.Slice((*int16)(data), int(bytes)/2)
	d.mu.Lock()
	d.captured(samples, &d.pending)
	d.mu.Unlock()
}

//export goFill
func goFill(h C.uintptr_t, data unsafe.Pointer, bytes C.int) {
	d, ok := cgo.Handle(h).Value().(*darwinCard)
	if !ok || bytes <= 0 {
		return
	}
	d.fill(unsafe.Slice((*int16)(data), int(bytes)/2))
}

func openCard(c Card) (Endpoint, error) {
	d := &darwinCard{cardEndpoint: newCardEndpoint()}
	h := cgo.NewHandle(d)
	uid := C.CString(c.ID)
	defer C.free(unsafe.Pointer(uid))
	var in, out C.AudioQueueRef
	if st := C.mq_open(uid, C.uintptr_t(h), &in, &out); st != 0 {
		h.Delete()
		return nil, fmt.Errorf("CoreAudio: opening %s failed (OSStatus %d)", c.Name, int32(st))
	}
	d.stop = func() {
		C.mq_close(in, out) // waits until the callbacks have finished
		h.Delete()
	}
	return d, nil
}
