// tinyvm in C: the smallest KVM-based virtual machine.
//
// Mirrors the Rust version: allocate guest memory, create one vCPU in 16-bit
// real mode, run a tiny hand-written program that prints over COM1 (0x3F8),
// and exit on HLT.
//
// Build:  cc -O2 -Wall -o tinyvm tinyvm.c
// Run:    ./tinyvm

#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <linux/kvm.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#define MEM_SIZE    (4 * 1024 * 1024) // 4 MiB
#define CODE_ADDR   0x1000
#define SERIAL_PORT 0x3F8
#define STACK_ADDR  0x8000

static const char MESSAGE[] = "Hello from tinyvm\n";

static void die(const char *msg)
{
    perror(msg);
    exit(EXIT_FAILURE);
}

// Builds the raw 16-bit real-mode machine code:
//
//   mov dx, SERIAL_PORT
//   mov al, byte   ; repeated for every byte of MESSAGE
//   out dx, al
//   hlt
static size_t build_guest_code(uint8_t *buf)
{
    size_t n = 0;

    buf[n++] = 0xBA; // mov dx, imm16
    buf[n++] = SERIAL_PORT & 0xff;
    buf[n++] = (SERIAL_PORT >> 8) & 0xff;

    for (const char *p = MESSAGE; *p != '\0'; p++) {
        buf[n++] = 0xB0; // mov al, imm8
        buf[n++] = (uint8_t)*p;
        buf[n++] = 0xEE; // out dx, al
    }

    buf[n++] = 0xF4; // hlt
    return n;
}

int main(void)
{
    int kvmfd = open("/dev/kvm", O_RDWR | O_CLOEXEC);
    if (kvmfd < 0)
        die("open /dev/kvm");

    int vmfd = ioctl(kvmfd, KVM_CREATE_VM, 0);
    if (vmfd < 0)
        die("KVM_CREATE_VM");

    void *mem = mmap(NULL, MEM_SIZE, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (mem == MAP_FAILED)
        die("mmap guest memory");

    struct kvm_userspace_memory_region region = {
        .slot = 0,
        .flags = 0,
        .guest_phys_addr = 0,
        .memory_size = MEM_SIZE,
        .userspace_addr = (uint64_t)(uintptr_t)mem,
    };
    if (ioctl(vmfd, KVM_SET_USER_MEMORY_REGION, &region) < 0)
        die("KVM_SET_USER_MEMORY_REGION");

    int vcpufd = ioctl(vmfd, KVM_CREATE_VCPU, 0);
    if (vcpufd < 0)
        die("KVM_CREATE_VCPU");

    int run_size = ioctl(kvmfd, KVM_GET_VCPU_MMAP_SIZE, 0);
    if (run_size < 0)
        die("KVM_GET_VCPU_MMAP_SIZE");
    struct kvm_run *run = mmap(NULL, (size_t)run_size, PROT_READ | PROT_WRITE,
                               MAP_SHARED, vcpufd, 0);
    if (run == MAP_FAILED)
        die("mmap kvm_run");

    // Load the guest program at GPA CODE_ADDR.
    uint8_t code[256];
    size_t code_len = build_guest_code(code);
    memcpy((uint8_t *)mem + CODE_ADDR, code, code_len);

    // Put the vCPU into 16-bit real mode with CS.base = 0.
    struct kvm_sregs sregs;
    if (ioctl(vcpufd, KVM_GET_SREGS, &sregs) < 0)
        die("KVM_GET_SREGS");

    struct kvm_segment data = {
        .base = 0,
        .limit = 0xffff,
        .selector = 0,
        .type = 3, // read/write data
        .present = 1,
        .dpl = 0,
        .db = 0,
        .s = 1,
        .l = 0,
        .g = 0,
    };
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    sregs.cs = data;
    sregs.cs.type = 11; // execute/read code
    sregs.cr0 &= ~((1ULL << 31) | 1ULL); // clear PG and PE

    if (ioctl(vcpufd, KVM_SET_SREGS, &sregs) < 0)
        die("KVM_SET_SREGS");

    struct kvm_regs regs;
    if (ioctl(vcpufd, KVM_GET_REGS, &regs) < 0)
        die("KVM_GET_REGS");
    regs.rip = CODE_ADDR;
    regs.rflags = 0x2;
    regs.rsp = STACK_ADDR;
    if (ioctl(vcpufd, KVM_SET_REGS, &regs) < 0)
        die("KVM_SET_REGS");

    // Run the vCPU and emulate the serial port on stdout.
    for (;;) {
        if (ioctl(vcpufd, KVM_RUN, 0) < 0)
            die("KVM_RUN");

        switch (run->exit_reason) {
        case KVM_EXIT_IO:
            if (run->io.port == SERIAL_PORT &&
                run->io.direction == KVM_EXIT_IO_OUT) {
                uint8_t *p = (uint8_t *)run + run->io.data_offset;
                fwrite(p, 1, (size_t)run->io.size * run->io.count, stdout);
                fflush(stdout);
            }
            break;
        case KVM_EXIT_HLT:
        case KVM_EXIT_SHUTDOWN:
            return EXIT_SUCCESS;
        default:
            fprintf(stderr, "unhandled vCPU exit: %u\n", run->exit_reason);
            return EXIT_FAILURE;
        }
    }
}
