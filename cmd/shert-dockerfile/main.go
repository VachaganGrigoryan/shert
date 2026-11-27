package main

import (
	"fmt"
	"os"

	"shert/internal/frontend"
)

func main() {
	if err := frontend.Serve(os.Stdin, os.Stdout); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
