CC ?= cc
CFLAGS ?= -O2 -Wall -Wextra

driftnet-tx: driftnet-tx.c
	$(CC) $(CFLAGS) -o driftnet-tx driftnet-tx.c -lm

clean:
	rm -f driftnet-tx
