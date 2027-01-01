/* SPDX-License-Identifier: Apache-2.0 */
#include <splibc.h>

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(2, "用法：sudo spk-livepatch /path/to/patch.elf | sudo spk-livepatch --remove\n");
        return 2;
    }
    if (geteuid() != 0) {
        fprintf(2, "请用 sudo 运行。\n");
        return 1;
    }
    char uts[6][65];
    if (__syscall_ret(__syscall6(63, (long)uts, 0, 0, 0, 0, 0)) < 0 || strcmp(uts[0], "SpaceKernel")) {
        fprintf(2, "此工具仅支持 SpaceKernel；不在其他内核中加载补丁。\n");
        return 1;
    }
    if (!strcmp(argv[1], "--remove")) {
        if (delete_module("spk_livepatch", 0) == 0) { puts("已撤销热补丁，无需重启。"); return 0; }
    } else {
        int fd = open(argv[1], O_RDONLY | O_CLOEXEC | O_NONBLOCK);
        if (fd >= 0) {
            struct stat st;
            unsigned char h[20];
            if (fstat(fd, &st) < 0 || !S_ISREG(st.st_mode) || st.st_size < 64 || st.st_size > 64 * 1024 * 1024 ||
                pread(fd, h, sizeof(h), 0) != sizeof(h) || memcmp(h, "\177ELF\002\001\001", 7) ||
                h[16] != 1 || h[17] || h[18] != 62 || h[19]) {
                fprintf(2, "需要 x86_64 可重定位的 SpaceKernel 热补丁 ELF，不接受完整内核。\n");
                close(fd);
                return 1;
            }
            int rc = finit_module(fd, "spk_livepatch=1", 0), error = errno;
            close(fd);
            if (rc == 0) { puts("热补丁已生效，无需重启。"); return 0; }
            errno = error;
        }
    }
    fprintf(2, "热补丁操作失败：%s\n", strerror(errno));
    return 1;
}
