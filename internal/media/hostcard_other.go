//go:build !(darwin && cgo)

package media

import "fmt"

// Cards lists this computer's sound cards; only macOS is written so far.
func Cards() ([]Card, error) { return nil, nil }

func openCard(c Card) (Endpoint, error) {
	return nil, fmt.Errorf("%w: sound cards are only supported on macOS so far", ErrNoSource)
}
