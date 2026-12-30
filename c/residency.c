#define _GNU_SOURCE
// What src/residency.blood has to know about a descriptor and Blood's library can't tell it.
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#ifdef __linux__
#include <sys/stat.h>
#include <sys/vfs.h>
#endif

// 1 on a file system whose locks no other host can bypass, 0 on any other, -1 with errno on an error.
// The list is the one of Kizuna's check_local_filesystem.
int32_t rg_is_local_fs(int32_t fd) {
#ifdef __linux__
  struct statfs s;
  if (fstatfs(fd, &s) != 0) return -1;
  switch ((uint32_t)s.f_type) {
  case 0xEF53:     // ext4
  case 0x58465342: // XFS
  case 0x9123683E: // Btrfs
  case 0x2FC12FC1: // ZFS
  case 0x01021994: // tmpfs
  case 0xF2F52010: // F2FS
  case 0xCA451A4E: // bcachefs
  case 0x794C7630: // overlayfs
    return 1;
  }
  return 0;
#else
  (void)fd;
  errno = ENOTSUP;
  return -1;
#endif
}

// The number of the mount that fd is on, which differs between bind mounts of one device. 0, or -1 with
// errno, also when the kernel doesn't say.
int32_t rg_mount_id(int32_t fd, uint64_t *out) {
#if defined(__linux__) && defined(STATX_MNT_ID)
  struct statx s;
  if (statx(fd, "", AT_EMPTY_PATH, STATX_MNT_ID, &s) != 0) return -1;
  if (s.stx_mask & STATX_MNT_ID) {
    *out = s.stx_mnt_id;
    return 0;
  }
#else
  (void)fd;
  (void)out;
#endif
  errno = ENOTSUP;
  return -1;
}
