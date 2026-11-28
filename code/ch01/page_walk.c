/*
 * page_walk.c - what do two layers of page tables cost, and how much do
 * huge pages win back? (The table in "Nothing is free: the
 * two-dimensional walk".)
 *
 * The test reads 1 GiB of memory in random order. The memory holds a
 * chain of pointers, one per 64-byte cache line, shuffled into a single
 * random cycle, so nearly every load misses the TLB and needs a full
 * page walk. Each load depends on the one before, so loads cannot
 * overlap. The test runs four times:
 *
 *   No VM, 4 KiB pages   this process follows the chain itself
 *   VM, 4 KiB / 4 KiB    the guest's page tables map 4 KiB pages, and
 *                        guest memory is backed by 4 KiB host pages,
 *                        so the EPT maps 4 KiB pages too
 *   VM, 4 KiB / 2 MiB    the same guest, with guest memory backed by
 *                        transparent huge pages, so KVM maps 2 MiB
 *                        pages in the EPT
 *   VM, 2 MiB / 2 MiB    the guest's page tables map 2 MiB pages too
 *
 * The VM is a minimal KVM VMM in C. The guest is four instructions of
 * 64-bit code, started directly in long mode.
 *
 * If you are new to this, three ideas explain why the numbers differ:
 *
 *   - Every load uses a virtual address. The CPU translates it to a
 *     physical address, and keeps recent translations in the TLB, a
 *     small cache. 1 GiB of 4 KiB pages is 262,144 pages, far more
 *     than the TLB holds, so a random load almost always misses it.
 *   - On a miss, the CPU walks the page tables: four dependent memory
 *     reads (chapter 1, "Memory: virtual addresses and page tables").
 *   - Inside a VM every guest page-table entry sits at a guest
 *     physical address, which the EPT must translate first. A miss can
 *     then cost up to 24 reads ("Nothing is free"). 2 MiB pages make
 *     both trees one level shorter and need 512 times fewer TLB
 *     entries for the same memory.
 *
 * See exit_cost.c for an introduction to fds, ioctl() and KVM_RUN.
 *
 * Needs read/write access to /dev/kvm, about 1.1 GiB of free memory,
 * and transparent huge pages set to "always" or "madvise". The last
 * line of output says how much guest memory was in huge pages.
 *
 * Build and run:  cc -O2 -o page_walk page_walk.c && ./page_walk
 */
#include <err.h>        /* err(), errx(): print a message and exit */
#include <fcntl.h>      /* open() */
#include <linux/kvm.h>  /* KVM's ioctl numbers and structures */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>  /* ioctl() */
#include <sys/mman.h>   /* mmap(), madvise() */
#include <time.h>       /* clock_gettime() */
#include <unistd.h>     /* close() */

#define KiB (1UL << 10)
#define MiB (1UL << 20)
#define GiB (1UL << 30)

/*
 * The CPU moves memory to and from its caches in 64-byte cache lines.
 * One pointer per line means every load touches a different line, so
 * no load is served by a line an earlier load already fetched.
 */
#define LINE 64 /* bytes per pointer: one cache line */
#define DATA_SIZE GiB /* the memory the test reads */
static const uint64_t nlines = DATA_SIZE / LINE; /* 16 Mi pointers */

/*
 * Guest-physical memory layout. The guest's page tables map all of it
 * at the same virtual addresses (an identity map), so inside the guest
 * virtual address X is guest physical address X. That keeps the guest
 * simple: its code and data need no relocating.
 */
#define GDT_ADDR 0x1000UL
#define PML4_ADDR 0x2000UL /* page-table root, in CR3 */
#define PDPT_ADDR 0x3000UL
#define PD_ADDR 0x4000UL /* two page directories: 0-1 GiB, 1-2 GiB */
#define CODE_ADDR 0x10000UL
#define PT_ADDR 0x100000UL /* 4 KiB page tables, when used */
#define DATA_ADDR (8 * MiB) /* the pointer chain */
#define MEM_SIZE (DATA_ADDR + DATA_SIZE)
#define NUM_2M (MEM_SIZE / (2 * MiB)) /* 2 MiB regions to map */

/*
 * Page-table entry bits. An entry is 8 bytes: the physical address of
 * the next table (or of the page) in the middle bits, and flags, most
 * of them in the low bits. The addresses are multiples of 4 KiB, so
 * their low 12 bits are always 0 and are free to hold flags.
 */
#define PTE_PRESENT 0x1UL /* 0 here would make the walk fault */
#define PTE_WRITE 0x2UL /* the page may be written, not just read */
#define PTE_HUGE 0x80UL /* in a page directory: maps a 2 MiB page */

/*
 * The guest, as 64-bit machine code: one string literal per
 * instruction, which C joins into a single array. The CPU runs these
 * bytes directly. There is no assembler step.
 *
 * On entry RBX holds the chain's base address, RAX the offset of the
 * first pointer (0) and RCX the number of loads (see run_guest). The
 * loop reads 8 bytes at RBX + RAX into RAX: the offset of the next
 * line. "dec rcx" counts down and sets the zero flag at 0, and "jnz"
 * jumps back until then. HLT ends the test: KVM_RUN returns with
 * KVM_EXIT_HLT.
 *
 * 0x48 is the REX.W prefix that makes an instruction 64-bit. The jnz
 * offset 0xf7 is -9: back to offset 0.
 */
/* clang-format off */
static const uint8_t guest_code[] =
	/* bytes */         /* off label insn operands       note         */
	"\x48\x8b\x04\x03"  /* 00  loop: mov  rax, [rbx+rax] next pointer */
	"\x48\xff\xc9"      /* 04        dec  rcx            count down   */
	"\x75\xf7"          /* 07        jnz  loop           back to 00   */
	"\xf4";             /* 09        hlt                 KVM_EXIT_HLT */
/* clang-format on */

/*
 * The current time in nanoseconds. CLOCK_MONOTONIC never jumps when
 * the wall-clock time is changed, so it is the right clock for timing.
 */
static double now_ns(void)
{
	struct timespec ts;

	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (double)ts.tv_sec * 1e9 + (double)ts.tv_nsec;
}

/* xorshift64: a small, fast pseudo-random generator. */
static uint64_t next_random(uint64_t *state)
{
	*state ^= *state << 13;
	*state ^= *state >> 7;
	*state ^= *state << 17;
	return *state;
}

/*
 * Fill data with one random cycle through all of its cache lines. Each
 * line's first 8 bytes hold the offset of the next line, so the same
 * chain works at any base address, in this process or in the guest.
 *
 * Why random: CPUs spot loads that walk through memory in order and
 * fetch the next lines early (prefetching). A random order defeats
 * that. Why a chain: each load needs the value of the one before to
 * know where to go next, so the CPU cannot start loads early or run
 * them side by side. The time per load is then the full cost of one
 * trip to memory, TLB miss and page walk included.
 */
static void build_chain(uint8_t *data)
{
	uint64_t seed = 0x9e3779b97f4a7c15; /* the same chain every run */
	uint32_t *next = malloc(nlines * sizeof(*next));

	if (!next)
		err(1, "malloc");
	for (uint32_t i = 0; i < nlines; i++)
		next[i] = i;

	/*
	 * Sattolo's shuffle: unlike an ordinary shuffle, the result is a
	 * single cycle, so following it from any line visits every line
	 * once before it comes back. An ordinary shuffle could leave short
	 * loops that keep re-reading a few lines from the cache.
	 */
	for (uint32_t i = nlines - 1; i > 0; i--) {
		uint32_t j = (uint32_t)(next_random(&seed) % i);
		uint32_t tmp = next[i];

		next[i] = next[j];
		next[j] = tmp;
	}

	/* Line i points to line next[i], stored as a byte offset. */
	for (uint64_t i = 0; i < nlines; i++)
		*(uint64_t *)(data + i * LINE) = (uint64_t)next[i] * LINE;
	free(next);
}

/*
 * Map anonymous memory aligned to 2 MiB, and ask for huge pages or for
 * small ones.
 *
 * mmap() only reserves addresses. The kernel finds physical memory for
 * a page the first time it is touched: the CPU takes a page fault (the
 * entry is not present), and the kernel's fault handler fills it in.
 *
 * madvise(MADV_HUGEPAGE) asks the kernel to back the region with
 * transparent huge pages: one 2 MiB physical page per 2 MiB of
 * addresses instead of 512 small ones. That only works for a 2 MiB
 * region that starts on a 2 MiB boundary, hence the alignment.
 * MADV_NOHUGEPAGE asks for small pages only.
 */
static uint8_t *alloc_aligned(size_t size, int huge)
{
	/*
	 * Over-allocate by 2 MiB, then round the start up to the next
	 * 2 MiB boundary. MAP_NORESERVE: don't set aside swap space for
	 * the whole region up front.
	 */
	uint8_t *raw = mmap(NULL, size + 2 * MiB, PROT_READ | PROT_WRITE,
			    MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
	if (raw == MAP_FAILED)
		err(1, "mmap");

	/* Add 2 MiB - 1, then clear the low 21 bits: rounds up. */
	uintptr_t aligned = ((uintptr_t)raw + 2 * MiB - 1) & ~(2 * MiB - 1);
	uint8_t *mem = (uint8_t *)aligned;

	if (madvise(mem, size, huge ? MADV_HUGEPAGE : MADV_NOHUGEPAGE) < 0)
		err(1, "madvise");
	return mem;
}

/*
 * How much of the mapping that holds addr is in huge pages, in MiB.
 * /proc/self/smaps lists every mapping of this process, each with a
 * header line and then fields; AnonHugePages is the amount backed by
 * transparent huge pages. madvise() is only a request, so this checks
 * what the kernel actually did.
 */
static unsigned long huge_mib(const void *addr)
{
	char line[256];
	unsigned long start, end, kb = 0;
	int in_mapping = 0;
	FILE *smaps = fopen("/proc/self/smaps", "r");

	if (!smaps)
		return 0;
	while (fgets(line, sizeof(line), smaps)) {
		/* A mapping's header line starts "start-end ". */
		if (sscanf(line, "%lx-%lx ", &start, &end) == 2)
			in_mapping = start <= (uintptr_t)addr &&
				     (uintptr_t)addr < end;
		else if (in_mapping &&
			 sscanf(line, "AnonHugePages: %lu kB", &kb) == 1)
			break;
	}
	fclose(smaps);
	return kb / 1024;
}

/* Follow the chain without a VM. Returns ns per load. */
static double walk_native(void)
{
	uint8_t *data = alloc_aligned(DATA_SIZE, 0);

	/*
	 * volatile tells the compiler that every read and write of offset
	 * matters, so it cannot drop or merge the loads even though the
	 * result is never printed.
	 */
	volatile uint64_t offset = 0;

	build_chain(data);

	/*
	 * A warm-up pass first. build_chain() already touched every page,
	 * so there are no page faults left, and this pass fills the caches
	 * as far as they go. The timed pass then measures steady state.
	 */
	for (uint64_t i = 0; i < nlines; i++)
		offset = *(uint64_t *)(data + offset);

	double start = now_ns();
	for (uint64_t i = 0; i < nlines; i++)
		offset = *(uint64_t *)(data + offset);
	double ns = (now_ns() - start) / (double)nlines;

	munmap(data, DATA_SIZE);
	return ns;
}

/*
 * Identity-map all of guest memory with 4 KiB or 2 MiB pages. The
 * guest's own page tables, written here by the VMM before the guest
 * starts, exactly as chapter 1 describes them: PML4 -> PDPT -> page
 * directory -> page table. One PDPT entry covers 1 GiB, one page
 * directory entry 2 MiB, one page table entry 4 KiB.
 */
static void build_page_tables(uint8_t *mem, int guest_huge)
{
	uint64_t *pml4 = (uint64_t *)(mem + PML4_ADDR);
	uint64_t *pdpt = (uint64_t *)(mem + PDPT_ADDR);
	uint64_t *pd = (uint64_t *)(mem + PD_ADDR); /* both, back to back */

	/*
	 * Guest memory is 1,032 MiB, just over 1 GiB, so it needs two
	 * PDPT entries and two page directories. Because the directories
	 * sit next to each other, pd[512] is the first entry of the second
	 * one, and the loop below can treat them as one array.
	 */
	pml4[0] = PDPT_ADDR | PTE_PRESENT | PTE_WRITE;
	pdpt[0] = PD_ADDR | PTE_PRESENT | PTE_WRITE;
	pdpt[1] = (PD_ADDR + 4 * KiB) | PTE_PRESENT | PTE_WRITE;

	for (uint64_t i = 0; i < NUM_2M; i++) {
		uint64_t base = i * 2 * MiB;

		if (guest_huge) {
			/* The page directory entry maps 2 MiB itself. */
			pd[i] = base | PTE_PRESENT | PTE_WRITE | PTE_HUGE;
			continue;
		}

		/* One page table of 512 entries per 2 MiB region. */
		uint64_t pt_addr = PT_ADDR + i * 4 * KiB;
		uint64_t *pt = (uint64_t *)(mem + pt_addr);

		pd[i] = pt_addr | PTE_PRESENT | PTE_WRITE;
		for (uint64_t j = 0; j < 512; j++)
			pt[j] = (base + j * 4 * KiB) | PTE_PRESENT | PTE_WRITE;
	}
}

/*
 * Put the vCPU straight into 64-bit long mode. A real kernel gets there
 * in steps from real mode. A VMM can set the end state directly, by
 * writing the registers a kernel would have set.
 */
static void set_long_mode(int vcpu_fd, uint8_t *mem)
{
	/*
	 * The GDT (global descriptor table) describes memory segments, a
	 * leftover of 16- and 32-bit x86. Long mode ignores most of it,
	 * but still requires a code segment marked "64-bit". Each 8-byte
	 * descriptor packs a base, a limit and access bits.
	 */
	uint64_t *gdt = (uint64_t *)(mem + GDT_ADDR);
	struct kvm_sregs sregs;

	gdt[0] = 0; /* the null descriptor */
	gdt[1] = 0x00af9b000000ffffULL; /* 0x08: 64-bit code, ring 0 */
	gdt[2] = 0x00cf93000000ffffULL; /* 0x10: data, read/write */

	if (ioctl(vcpu_fd, KVM_GET_SREGS, &sregs) < 0)
		err(1, "KVM_GET_SREGS");

	/*
	 * A segment register has a visible part (the selector, which
	 * names a GDT entry) and a hidden part, which the CPU normally
	 * copies from that entry. KVM lets the VMM set the hidden part
	 * directly, so the values here must match the GDT above.
	 */
	struct kvm_segment code = {
		.base = 0, .limit = 0xffffffff, .selector = 0x08,
		.type = 0xb, .present = 1, .dpl = 0, .db = 0, .s = 1,
		.l = 1, .g = 1, /* l = 1: a 64-bit code segment */
	};
	struct kvm_segment data = code;

	data.selector = 0x10;
	data.type = 0x3;
	data.db = 1;
	data.l = 0;
	sregs.cs = code;
	sregs.ds = sregs.es = sregs.fs = sregs.gs = sregs.ss = data;
	sregs.gdt.base = GDT_ADDR;
	sregs.gdt.limit = 3 * 8 - 1; /* three entries, minus one */

	/*
	 * The control registers switch the modes on. CR3 holds the
	 * physical address of the PML4, the root of the page tables. PAE
	 * selects the 8-byte entries that 64-bit page tables use. PE turns
	 * on protected mode and PG turns on paging. In EFER, LME enables
	 * long mode and LMA says it is active.
	 */
	sregs.cr3 = PML4_ADDR;
	sregs.cr4 |= 1UL << 5; /* PAE */
	sregs.cr0 |= 1UL << 0 | 1UL << 31; /* PE, PG */
	sregs.efer |= 1UL << 8 | 1UL << 10; /* LME, LMA */
	if (ioctl(vcpu_fd, KVM_SET_SREGS, &sregs) < 0)
		err(1, "KVM_SET_SREGS");
}

/*
 * Let the guest make `loads` loads, and wait for its HLT. The guest
 * causes no heavy exits on the way, so one KVM_RUN is enough. Exits
 * for host timer interrupts are light: KVM handles them and re-enters
 * the guest without returning here.
 */
static void run_guest(int vcpu_fd, struct kvm_run *run, uint64_t loads)
{
	struct kvm_regs regs = {
		.rip = CODE_ADDR, /* the instruction pointer */
		.rflags = 0x2, /* bit 1 is reserved and must be 1 */
		.rax = 0, /* offset of the first pointer */
		.rbx = DATA_ADDR, /* base of the chain */
		.rcx = loads,
	};

	if (ioctl(vcpu_fd, KVM_SET_REGS, &regs) < 0)
		err(1, "KVM_SET_REGS");
	if (ioctl(vcpu_fd, KVM_RUN, 0) < 0)
		err(1, "KVM_RUN");
	if (run->exit_reason != KVM_EXIT_HLT)
		errx(1, "unexpected exit reason %u", run->exit_reason);
}

/*
 * KVM refuses long mode unless the guest's CPUID says the CPU has it.
 * The VMM decides what CPUID tells the guest. Here the guest is offered
 * everything KVM supports on this machine, long mode included.
 */
static void set_cpuid(int kvm_fd, int vcpu_fd)
{
	size_t size = sizeof(struct kvm_cpuid2) +
		      256 * sizeof(struct kvm_cpuid_entry2);
	struct kvm_cpuid2 *cpuid = calloc(1, size);

	if (!cpuid)
		err(1, "calloc");
	cpuid->nent = 256; /* room for up to 256 CPUID entries */
	if (ioctl(kvm_fd, KVM_GET_SUPPORTED_CPUID, cpuid) < 0)
		err(1, "KVM_GET_SUPPORTED_CPUID");
	if (ioctl(vcpu_fd, KVM_SET_CPUID2, cpuid) < 0)
		err(1, "KVM_SET_CPUID2");
	free(cpuid);
}

/*
 * Follow the chain inside a new VM. guest_huge picks the guest's page
 * size, host_huge the host's (and so the EPT's). Returns ns per load
 * and stores how much guest memory was in host huge pages.
 *
 * KVM maps guest memory in the EPT with pages as large as the host's
 * own mapping of it, which is why host_huge controls the EPT page size.
 */
static double walk_vm(int kvm_fd, int guest_huge, int host_huge,
		      unsigned long *huge)
{
	/* Guest memory: page tables, code and the chain. */
	uint8_t *mem = alloc_aligned(MEM_SIZE, host_huge);

	/* The VMM writes the guest's memory before the guest starts. */
	build_page_tables(mem, guest_huge);
	/* sizeof - 1: the bytes, without the string's closing NUL. */
	memcpy(mem + CODE_ADDR, guest_code, sizeof(guest_code) - 1);
	build_chain(mem + DATA_ADDR);

	/* A new VM for each setup, so each starts with an empty EPT. */
	int vm_fd = ioctl(kvm_fd, KVM_CREATE_VM, 0);
	if (vm_fd < 0)
		err(1, "KVM_CREATE_VM");

	/* Guest physical 0 to MEM_SIZE is mem in this process. */
	struct kvm_userspace_memory_region region = {
		.slot = 0,
		.guest_phys_addr = 0,
		.memory_size = MEM_SIZE,
		.userspace_addr = (uintptr_t)mem,
	};
	if (ioctl(vm_fd, KVM_SET_USER_MEMORY_REGION, &region) < 0)
		err(1, "KVM_SET_USER_MEMORY_REGION");

	int vcpu_fd = ioctl(vm_fd, KVM_CREATE_VCPU, 0);
	if (vcpu_fd < 0)
		err(1, "KVM_CREATE_VCPU");
	set_cpuid(kvm_fd, vcpu_fd);
	set_long_mode(vcpu_fd, mem);

	/* kvm_run: where KVM reports why KVM_RUN returned. */
	int run_size = ioctl(kvm_fd, KVM_GET_VCPU_MMAP_SIZE, 0);
	if (run_size < 0)
		err(1, "KVM_GET_VCPU_MMAP_SIZE");
	struct kvm_run *run = mmap(NULL, run_size, PROT_READ | PROT_WRITE,
				   MAP_SHARED, vcpu_fd, 0);
	if (run == MAP_FAILED)
		err(1, "mmap kvm_run");

	/*
	 * The first pass is not timed. KVM fills in the EPT lazily: the
	 * first touch of each guest page is an EPT violation, a VM exit
	 * that KVM handles by adding the mapping. The timed pass then
	 * measures only page walks, not EPT setup.
	 */
	run_guest(vcpu_fd, run, nlines);

	double start = now_ns();
	run_guest(vcpu_fd, run, nlines);
	double ns = (now_ns() - start) / (double)nlines;

	*huge = huge_mib(mem);
	munmap(run, run_size);
	close(vcpu_fd);
	close(vm_fd);
	munmap(mem, MEM_SIZE);
	return ns;
}

static void report(const char *setup, double ns)
{
	printf("%-40s %5.1f ns\n", setup, ns);
	fflush(stdout); /* each row takes a few seconds */
}

int main(void)
{
	unsigned long huge_a, huge_b, huge_c;
	int kvm_fd = open("/dev/kvm", O_RDWR | O_CLOEXEC);

	if (kvm_fd < 0)
		err(1, "cannot open /dev/kvm (is KVM loaded, and can you "
		       "read and write it?)");
	if (ioctl(kvm_fd, KVM_GET_API_VERSION, 0) != KVM_API_VERSION)
		errx(1, "unexpected KVM API version");

	printf("%lu random loads over 1 GiB, after one warm-up pass\n",
	       nlines);
	printf("%-40s %s\n", "Setup (guest page size / EPT page size)",
	       "Time per memory load");

	/* Arguments to walk_vm: guest huge pages?, host huge pages? */
	report("No VM, 4 KiB pages", walk_native());
	report("VM, 4 KiB / 4 KiB", walk_vm(kvm_fd, 0, 0, &huge_a));
	report("VM, 4 KiB / 2 MiB", walk_vm(kvm_fd, 0, 1, &huge_b));
	report("VM, 2 MiB / 2 MiB", walk_vm(kvm_fd, 1, 1, &huge_c));

	printf("guest memory in host huge pages: %lu, %lu, %lu of %lu MiB\n",
	       huge_a, huge_b, huge_c, MEM_SIZE / MiB);
	if (huge_b == 0 || huge_c == 0)
		printf("no huge pages: check "
		       "/sys/kernel/mm/transparent_hugepage/enabled\n");
	return 0;
}
