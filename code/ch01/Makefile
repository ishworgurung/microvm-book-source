CFLAGS ?= -O2 -Wall -Wextra
PROGS  := popf cpuid_exit exit_cost page_walk

all: $(PROGS)
# Runs anywhere, with or without /dev/kvm.
run: all
	./popf
	./cpuid_exit
# Needs read/write access to /dev/kvm. page_walk takes about 15 s.
measure: all
	./exit_cost
	./page_walk
clean:
	rm -f $(PROGS)
.PHONY: all run measure clean
