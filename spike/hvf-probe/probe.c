// hvf-probe: can a Hypervisor.framework VMM snapshot and restore a guest by
// itself, without Virtualization.framework's encrypted save files?
//
//   probe save    <dir> <iters> <mem_mib>   run guest, snapshot to <dir>
//   probe restore <dir> <iters>             map <dir>/mem MAP_PRIVATE, continue
//   probe fork    <dir> <iters> <n>         n concurrent restores (n processes)
//
// The guest is a five-instruction loop at EL1 with the MMU off: increment the
// counter at IPA 0x1000, HVC to the host, repeat. A restore is correct if the
// counter continues from the saved value and the memory file is unchanged.
#include <Hypervisor/Hypervisor.h>
#include <fcntl.h>
#include <mach/mach_time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define MEM_IPA 0x40000000ULL
#define CODE_OFF 0x0
#define CTR_OFF 0x1000
#define GICD_IPA 0x08000000ULL
#define GICR_IPA 0x080a0000ULL

#define CHECK(x) do { hv_return_t r_ = (x); if (r_ != HV_SUCCESS) { \
    fprintf(stderr, "%s failed: 0x%x\n", #x, r_); exit(1); } } while (0)

static double ms_since(uint64_t t0) {
    static mach_timebase_info_data_t tb;
    if (!tb.denom) mach_timebase_info(&tb);
    return (double)(mach_absolute_time() - t0) * tb.numer / tb.denom / 1e6;
}

static const hv_sys_reg_t SYS_REGS[] = {
    HV_SYS_REG_SCTLR_EL1, HV_SYS_REG_TTBR0_EL1, HV_SYS_REG_TTBR1_EL1, HV_SYS_REG_TCR_EL1,
    HV_SYS_REG_MAIR_EL1, HV_SYS_REG_AMAIR_EL1, HV_SYS_REG_VBAR_EL1, HV_SYS_REG_CPACR_EL1,
    HV_SYS_REG_SP_EL0, HV_SYS_REG_SP_EL1, HV_SYS_REG_ELR_EL1, HV_SYS_REG_SPSR_EL1,
    HV_SYS_REG_ESR_EL1, HV_SYS_REG_FAR_EL1, HV_SYS_REG_AFSR0_EL1, HV_SYS_REG_AFSR1_EL1,
    HV_SYS_REG_PAR_EL1, HV_SYS_REG_CONTEXTIDR_EL1, HV_SYS_REG_TPIDR_EL0, HV_SYS_REG_TPIDRRO_EL0,
    HV_SYS_REG_TPIDR_EL1, HV_SYS_REG_CNTKCTL_EL1, HV_SYS_REG_CNTV_CTL_EL0, HV_SYS_REG_CNTV_CVAL_EL0,
    HV_SYS_REG_MDSCR_EL1,
};
#define NSYS (sizeof SYS_REGS / sizeof SYS_REGS[0])

struct cpu_state {
    uint64_t x[31], pc, cpsr, fpcr, fpsr;
    hv_simd_fp_uchar16_t q[32];
    uint64_t sys[NSYS];
    uint64_t vtimer_offset;
};

static void vm_setup(void) {
    hv_vm_config_t cfg = hv_vm_config_create();
    CHECK(hv_vm_create(cfg));
    os_release(cfg);
    hv_gic_config_t g = hv_gic_config_create();
    CHECK(hv_gic_config_set_distributor_base(g, GICD_IPA));
    CHECK(hv_gic_config_set_redistributor_base(g, GICR_IPA));
    CHECK(hv_gic_create(g));
    os_release(g);
}

// Run until `iters` HVC exits; returns the vCPU.
static void run(hv_vcpu_t cpu, hv_vcpu_exit_t *ex, int iters) {
    for (int i = 0; i < iters;) {
        CHECK(hv_vcpu_run(cpu));
        if (ex->reason != HV_EXIT_REASON_EXCEPTION) {
            fprintf(stderr, "unexpected exit reason %d\n", ex->reason);
            exit(1);
        }
        uint32_t ec = (uint32_t)(ex->exception.syndrome >> 26) & 0x3f;
        if (ec != 0x16) {
            uint64_t pc; hv_vcpu_get_reg(cpu, HV_REG_PC, &pc);
            fprintf(stderr, "unexpected exception EC=0x%x pc=0x%llx\n", ec, pc);
            exit(1);
        }
        i++;  // HVC: PC already points past the instruction.
    }
}

static void save_cpu(hv_vcpu_t cpu, struct cpu_state *s) {
    for (int i = 0; i < 31; i++) CHECK(hv_vcpu_get_reg(cpu, HV_REG_X0 + i, &s->x[i]));
    CHECK(hv_vcpu_get_reg(cpu, HV_REG_PC, &s->pc));
    CHECK(hv_vcpu_get_reg(cpu, HV_REG_CPSR, &s->cpsr));
    CHECK(hv_vcpu_get_reg(cpu, HV_REG_FPCR, &s->fpcr));
    CHECK(hv_vcpu_get_reg(cpu, HV_REG_FPSR, &s->fpsr));
    for (int i = 0; i < 32; i++) CHECK(hv_vcpu_get_simd_fp_reg(cpu, HV_SIMD_FP_REG_Q0 + i, &s->q[i]));
    for (size_t i = 0; i < NSYS; i++) CHECK(hv_vcpu_get_sys_reg(cpu, SYS_REGS[i], &s->sys[i]));
    CHECK(hv_vcpu_get_vtimer_offset(cpu, &s->vtimer_offset));
}

static void load_cpu(hv_vcpu_t cpu, const struct cpu_state *s) {
    for (int i = 0; i < 31; i++) CHECK(hv_vcpu_set_reg(cpu, HV_REG_X0 + i, s->x[i]));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, s->pc));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_CPSR, s->cpsr));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_FPCR, s->fpcr));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_FPSR, s->fpsr));
    for (int i = 0; i < 32; i++) CHECK(hv_vcpu_set_simd_fp_reg(cpu, HV_SIMD_FP_REG_Q0 + i, s->q[i]));
    for (size_t i = 0; i < NSYS; i++) CHECK(hv_vcpu_set_sys_reg(cpu, SYS_REGS[i], s->sys[i]));
    CHECK(hv_vcpu_set_vtimer_offset(cpu, s->vtimer_offset));
}

static char *path(const char *dir, const char *name) {
    static char buf[4][1024]; static int n;
    char *b = buf[n++ & 3];
    snprintf(b, 1024, "%s/%s", dir, name);
    return b;
}

static void write_file(const char *p, const void *data, size_t len) {
    int fd = open(p, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) { perror(p); exit(1); }
    // macOS write() rejects lengths of 2 GiB and more.
    for (size_t off = 0; off < len;) {
        size_t n = len - off > (1u << 30) ? (1u << 30) : len - off;
        ssize_t w = write(fd, (const uint8_t *)data + off, n);
        if (w <= 0) { perror(p); exit(1); }
        off += (size_t)w;
    }
    close(fd);
}

static void *read_file(const char *p, size_t *len) {
    int fd = open(p, O_RDONLY); struct stat st;
    if (fd < 0 || fstat(fd, &st)) { perror(p); exit(1); }
    void *b = malloc(st.st_size);
    if (read(fd, b, st.st_size) != st.st_size) { perror(p); exit(1); }
    close(fd); *len = st.st_size; return b;
}

static int do_save(const char *dir, int iters, size_t mem_mib) {
    size_t mem = mem_mib << 20;
    uint64_t t0 = mach_absolute_time();
    vm_setup();
    // Anonymous memory for a fresh guest; touch every page so the snapshot is
    // a realistic size (a booted Linux guest would have dirtied much of it).
    uint8_t *ram = mmap(NULL, mem, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
    for (size_t off = 0; off < mem; off += 16384) ram[off] = (uint8_t)(off >> 14);
    const uint32_t code[] = {
        0xf9400001,  // ldr x1, [x0]
        0x91000421,  // add x1, x1, #1
        0xf9000001,  // str x1, [x0]
        0xd4000002,  // hvc #0
        0x17fffffc,  // b -16
    };
    memcpy(ram + CODE_OFF, code, sizeof code);
    *(uint64_t *)(ram + CTR_OFF) = 0;
    CHECK(hv_vm_map(ram, MEM_IPA, mem, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));

    hv_vcpu_t cpu; hv_vcpu_exit_t *ex;
    CHECK(hv_vcpu_create(&cpu, &ex, NULL));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_PC, MEM_IPA + CODE_OFF));
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_CPSR, 0x3c5));  // EL1h, DAIF masked
    CHECK(hv_vcpu_set_reg(cpu, HV_REG_X0, MEM_IPA + CTR_OFF));
    double boot_ms = ms_since(t0);

    run(cpu, ex, iters);
    uint64_t t1 = mach_absolute_time();
    struct cpu_state cs; save_cpu(cpu, &cs);
    hv_gic_state_t gs = hv_gic_state_create();
    if (!gs) { fprintf(stderr, "hv_gic_state_create returned NULL\n"); return 1; }
    size_t gsz; CHECK(hv_gic_state_get_size(gs, &gsz));
    void *gdata = malloc(gsz); CHECK(hv_gic_state_get_data(gs, gdata));
    os_release(gs);
    write_file(path(dir, "cpu"), &cs, sizeof cs);
    write_file(path(dir, "gic"), gdata, gsz);
    write_file(path(dir, "mem"), ram, mem);
    double save_ms = ms_since(t1);
    printf("save: setup=%.2fms iters=%d counter=%llu cpu=%zuB gic=%zuB mem=%zuMiB save=%.1fms\n",
           boot_ms, iters, *(uint64_t *)(ram + CTR_OFF), sizeof cs, gsz, mem_mib, save_ms);
    return 0;
}

static int do_restore(const char *dir, int iters, int quiet) {
    uint64_t t0 = mach_absolute_time();
    vm_setup();
    int fd = open(path(dir, "mem"), O_RDONLY); struct stat st;
    if (fd < 0 || fstat(fd, &st)) { perror("mem"); return 1; }
    // Lazy and copy-on-write: pages fault in from the page cache on first
    // touch, writes stay private to this process, and the file never changes.
    uint8_t *ram = mmap(NULL, st.st_size, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    if (ram == MAP_FAILED) { perror("mmap"); return 1; }
    CHECK(hv_vm_map(ram, MEM_IPA, st.st_size, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
    hv_vcpu_t cpu; hv_vcpu_exit_t *ex;
    CHECK(hv_vcpu_create(&cpu, &ex, NULL));
    size_t len; struct cpu_state *cs = read_file(path(dir, "cpu"), &len);
    load_cpu(cpu, cs);
    void *gdata = read_file(path(dir, "gic"), &len);
    CHECK(hv_gic_set_state(gdata, len));
    uint64_t before = *(uint64_t *)(ram + CTR_OFF);
    double restore_ms = ms_since(t0);
    run(cpu, ex, iters);
    uint64_t after = *(uint64_t *)(ram + CTR_OFF);
    double total_ms = ms_since(t0);
    // PROBE_HOLD_S keeps the restored VM alive so host memory can be measured.
    if (getenv("PROBE_HOLD_S")) sleep(atoi(getenv("PROBE_HOLD_S")));
    // The file must still hold the saved counter.
    uint64_t on_disk; pread(fd, &on_disk, 8, CTR_OFF);
    int ok = after == before + iters && on_disk == before;
    if (!quiet || !ok)
        printf("restore: restore=%.2fms first-run=%.2fms counter %llu -> %llu file=%llu mem=%lldMiB %s\n",
               restore_ms, total_ms - restore_ms, before, after, on_disk, (long long)st.st_size >> 20,
               ok ? "OK" : "MISMATCH");
    return ok ? 0 : 1;
}

int main(int argc, char **argv) {
    if (argc >= 5 && !strcmp(argv[1], "save")) return do_save(argv[2], atoi(argv[3]), atoi(argv[4]));
    if (argc >= 4 && !strcmp(argv[1], "restore")) return do_restore(argv[2], atoi(argv[3]), 0);
    if (argc >= 5 && !strcmp(argv[1], "fork")) {
        int n = atoi(argv[4]), fails = 0;
        uint64_t t0 = mach_absolute_time();
        for (int i = 0; i < n; i++) if (fork() == 0) _exit(do_restore(argv[2], atoi(argv[3]), 1));
        for (int i = 0, st; i < n; i++) { wait(&st); fails += !WIFEXITED(st) || WEXITSTATUS(st); }
        printf("fork: %d concurrent restores in %.1fms, %d failed\n", n, ms_since(t0), fails);
        return fails != 0;
    }
    fprintf(stderr, "usage: probe save <dir> <iters> <mem_mib> | restore <dir> <iters> | fork <dir> <iters> <n>\n");
    return 2;
}
