/* Measure the cost of one RDTSC instruction, the instruction that
 * reads the CPU's time-stamp counter (TSC). KVM never makes RDTSC
 * cause a VM exit, so a guest pays the same cost as this program.
 *
 * The program runs RDTSC 100 million times in a row, five times
 * over, and prints the average wall-clock time per instruction.
 */
#include <stdint.h>
#include <stdio.h>
#include <time.h>
#include <x86intrin.h>

#define N 100000000L

int main(void)
{
	/* volatile stops the compiler from removing the loop. */
	volatile uint64_t sink = 0;
	struct timespec a, b;

	for (int run = 0; run < 5; run++) {
		clock_gettime(CLOCK_MONOTONIC, &a);
		for (long i = 0; i < N; i++)
			sink += __rdtsc();
		clock_gettime(CLOCK_MONOTONIC, &b);
		double elapsed_ns = (b.tv_sec - a.tv_sec) * 1e9 +
			    (b.tv_nsec - a.tv_nsec);
		printf("%.2f ns per RDTSC\n", elapsed_ns / N);
	}
	return 0;
}
