package main

import (
	"fmt"
	"os"

	"shert/internal/composefile"
	"shert/internal/frontend"
)

func main() {
	serve := frontend.Serve
	if len(os.Args) == 2 && os.Args[1] == "compose" {
		serve = composefile.Serve
	}
	if err := serve(os.Stdin, os.Stdout); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
