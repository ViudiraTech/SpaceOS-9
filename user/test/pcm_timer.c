// Run with a free ALSA playback device. Pass the card number (default 1).
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sound/asound.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define CHECK(x)                                                               \
  do {                                                                         \
    if (!(x)) {                                                                \
      fprintf(stderr, "pcm timer: line %d: %s errno=%d\n", __LINE__, #x,       \
              errno);                                                          \
      return 1;                                                                \
    }                                                                          \
  } while (0)

int main(int argc, char **argv) {
  int fd = open("/dev/snd/timer", O_RDONLY | O_NONBLOCK);
  CHECK(fd >= 0);
  struct snd_timer_select sel = {.id = {.dev_class = SNDRV_TIMER_CLASS_PCM,
                                        .card = argc > 1 ? atoi(argv[1]) : 1,
                                        .device = 0,
                                        .subdevice = 0}};
  // Use an idle mixer client, not the hardware substream which can be
  // playing session sounds even before the test starts.
  char path[64];
  snprintf(path, sizeof path, "/dev/snd/pcmC%dD0p", sel.id.card);
  int pcm = open(path, O_WRONLY | O_NONBLOCK);
  CHECK(pcm >= 0);
  // libasound synchronizes the control area before negotiating HW_PARAMS.
  struct snd_pcm_sync_ptr sync = {0};
  sync.c.control.avail_min = 1;
  CHECK(ioctl(pcm, SNDRV_PCM_IOCTL_SYNC_PTR, &sync) == 0);
  CHECK(sync.s.status.state == SNDRV_PCM_STATE_OPEN);
  sync.c.control.appl_ptr = 1;
  CHECK(ioctl(pcm, SNDRV_PCM_IOCTL_SYNC_PTR, &sync) == -1 && errno == EINVAL);
  sync.flags = SNDRV_PCM_SYNC_PTR_APPL | SNDRV_PCM_SYNC_PTR_AVAIL_MIN;
  sync.c.control.avail_min = 0;
  CHECK(ioctl(pcm, SNDRV_PCM_IOCTL_SYNC_PTR, &sync) == 0);
  CHECK(sync.c.control.appl_ptr == 0 && sync.c.control.avail_min == 1);
  struct snd_pcm_info pi = {0};
  CHECK(ioctl(pcm, SNDRV_PCM_IOCTL_INFO, &pi) == 0);
  sel.id.subdevice = pi.subdevice << 1;
  CHECK(ioctl(fd, SNDRV_TIMER_IOCTL_SELECT, &sel) == 0);
  struct snd_timer_info info = {0};
  CHECK(ioctl(fd, SNDRV_TIMER_IOCTL_INFO, &info) == 0);
  CHECK((info.flags & SNDRV_TIMER_FLG_SLAVE) && info.card == sel.id.card);
  struct snd_timer_params params = {
      .flags = SNDRV_TIMER_PSFLG_AUTO, .ticks = 1, .queue_size = 32};
  CHECK(ioctl(fd, SNDRV_TIMER_IOCTL_PARAMS, &params) == 0);
  CHECK(ioctl(fd, SNDRV_TIMER_IOCTL_START) == 0);
  struct pollfd pollfd = {.fd = fd, .events = POLLIN};
  CHECK(poll(&pollfd, 1, 100) == 0);
  CHECK(ioctl(fd, SNDRV_TIMER_IOCTL_STOP) == 0);
  close(pcm);
  sel.id.subdevice = 0;
  CHECK(ioctl(fd, SNDRV_TIMER_IOCTL_SELECT, &sel) == 0);
  CHECK(ioctl(fd, SNDRV_TIMER_IOCTL_PARAMS, &params) == 0);
  CHECK(ioctl(fd, SNDRV_TIMER_IOCTL_START) == 0);
  puts("PCM TIMER READY");
  fflush(stdout);
  CHECK(poll(&pollfd, 1, 8000) == 1);
  struct snd_timer_read tick;
  CHECK(read(fd, &tick, sizeof tick) == sizeof tick);
  CHECK(tick.ticks > 0 && tick.resolution > 0);
  CHECK(ioctl(fd, SNDRV_TIMER_IOCTL_STOP) == 0);
  printf("PCM TIMER PASS ticks=%u resolution=%u ns\n", tick.ticks,
         tick.resolution);
  close(fd);
  return 0;
}
