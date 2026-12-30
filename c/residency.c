#define _GNU_SOURCE
// What src/residency.blood has to know about a descriptor and Blood's library can't tell it.
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdint.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#ifdef __linux__
#include <sys/syscall.h>
#include <sys/vfs.h>
#endif
#ifndef O_PATH
#define O_PATH 0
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
  if (statx(fd, "", AT_EMPTY_PATH, STATX_MNT_ID, &s) != 0) {
    // Where the kernel or a container's filter doesn't know the call.
    if (errno == ENOSYS || errno == EPERM) errno = ENOTSUP;
    return -1;
  }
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

// Paths come with their length. 0, or -1 with errno for one that C can't take.
static int text_of(const uint8_t *path, size_t len, char out[PATH_MAX]) {
  if (len >= PATH_MAX) errno = ENAMETOOLONG;
  else if (len == 0 || memchr(path, 0, len)) errno = EINVAL;
  else {
    memcpy(out, path, len);
    out[len] = 0;
    return 0;
  }
  return -1;
}

static int same_mount(int32_t a, int32_t b, int32_t allow_mount_id) {
  struct stat s, t;
  if (fstat(a, &s) != 0 || fstat(b, &t) != 0 || s.st_dev != t.st_dev) return 0;
#ifdef __linux__
  uint64_t m, n;
  if (!allow_mount_id || rg_mount_id(a, &m) != 0 || rg_mount_id(b, &n) != 0) return 0;
  return m == n;
#else
  (void)allow_mount_id;
  return 1;
#endif
}

static int32_t open_beneath_impl(int32_t dir, const uint8_t *bytes, size_t len, int32_t flags, int32_t cross,
                                 int32_t allow_openat2, int32_t allow_mount_id) {
  char whole[PATH_MAX];
  if (text_of(bytes, len, whole) != 0) return -1;
  const char *path = whole;
  flags |= O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK;
#ifdef __linux__
  if (allow_openat2) {
    // openat2(2) and its struct open_how, which older headers don't have. The kernel checks every part itself.
    struct { uint64_t flags, mode, resolve; } how = {(uint32_t)flags, 0, 0x08 /* BENEATH */ | 0x04 /* NO_SYMLINKS */ | 0x02 /* NO_MAGICLINKS */};
    if (!cross) how.resolve |= 0x01; // NO_XDEV
    long got;
    do got = syscall(437, dir, path, &how, sizeof how);
    while (got < 0 && errno == EINTR);
    if (got >= 0 || (errno != ENOSYS && errno != EPERM)) return (int32_t)got;
  }
#else
  (void)allow_openat2;
#endif
  // The same by hand, one part at a time, where that call doesn't exist or a container's filter refuses it.
  for (int32_t at = dir;;) {
    char name[NAME_MAX + 1];
    size_t n = strcspn(path, "/");
    int last = path[n] == 0, next = -1;
    if (n == 0 || n > NAME_MAX) {
      errno = n == 0 ? EINVAL : ENAMETOOLONG;
    } else {
      memcpy(name, path, n);
      name[n] = 0;
      if (strcmp(name, "..") == 0) errno = EXDEV;
      else next = openat(at, name, last ? flags : O_PATH | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
    }
    if (next >= 0 && !cross && !same_mount(dir, next, allow_mount_id)) {
      close(next);
      next = -1;
      errno = EXDEV;
    }
    int e = errno;
    if (at != dir) close(at);
    errno = e;
    if (next < 0 || last) return next;
    at = next;
    path += n + 1;
  }
}

// Opens the path in bytes beneath dir to read it. No part of it may be a link, and unless cross is 1 none may be on
// another mount. It is relative, without "..". The descriptor, or -1 with errno: ELOOP or ENOTDIR for a
// link, EXDEV for a mount.
int32_t rg_open_beneath(int32_t dir, const uint8_t *bytes, size_t len, int32_t flags, int32_t cross) {
  return open_beneath_impl(dir, bytes, len, flags, cross, 1, 1);
}

// Exercises the component-walking fallback directly in tests, with or without mount IDs.
int32_t rg_open_beneath_walk(int32_t dir, const uint8_t *bytes, size_t len, int32_t flags, int32_t cross,
                             int32_t allow_mount_id) {
  return open_beneath_impl(dir, bytes, len, flags, cross, 0, allow_mount_id);
}

// 1 if the name in bytes in dir is the very file that is open as fd, 0 if it is another one by now, -1 with errno.
int32_t rg_is_entry(int32_t dir, const uint8_t *bytes, size_t len, int32_t fd) {
  char name[PATH_MAX];
  if (text_of(bytes, len, name) != 0) return -1;
  struct stat s, t;
  if (fstatat(dir, name, &s, AT_SYMLINK_NOFOLLOW) != 0 || fstat(fd, &t) != 0) return -1;
  return s.st_dev == t.st_dev && s.st_ino == t.st_ino;
}
