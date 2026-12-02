package port

import "golang.org/x/sys/unix"

const (
	ioctlGetTermios = unix.TIOCGETA
	ioctlSetTermios = unix.TIOCSETA
)

func setSpeed(t *unix.Termios, baud uint64) {
	t.Ispeed = baud
	t.Ospeed = baud
}
