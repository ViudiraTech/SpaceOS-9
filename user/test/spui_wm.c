/* Small EWMH/ICCCM regression for the spui window manager.
 * Run only on the Xvfb display which is hosting spui.
 */
#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XTest.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static Display *dpy;
static Window root;
static Atom a_active, a_move, a_supported, a_protocols, a_take_focus;

static int fail(const char *s) { fprintf(stderr, "spui-wm-test: %s\n", s); return 1; }

static int has_supported(Atom wanted) {
  Atom actual, *list = NULL;
  int format;
  unsigned long n = 0, bytes;
  int ok = 0;
  if (XGetWindowProperty(dpy, root, a_supported, 0, 4096, False, XA_ATOM,
                         &actual, &format, &n, &bytes,
                         (unsigned char **)&list) == Success && actual == XA_ATOM) {
    for (unsigned long i = 0; i < n; i++)
      if (list[i] == wanted) ok = 1;
  }
  if (list) XFree(list);
  return ok;
}

static void message(Window w, Atom type, long d0, long d1, long d2) {
  XClientMessageEvent e;
  memset(&e, 0, sizeof e);
  e.type = ClientMessage;
  e.window = w;
  e.message_type = type;
  e.format = 32;
  e.data.l[0] = d0;
  e.data.l[1] = d1;
  e.data.l[2] = d2;
  XSendEvent(dpy, root, False, SubstructureRedirectMask | SubstructureNotifyMask,
             (XEvent *)&e);
  XFlush(dpy);
}

static int active_is(Window w) {
  Atom actual;
  int format;
  unsigned long n, bytes;
  unsigned char *p = NULL;
  int ok = XGetWindowProperty(dpy, root, a_active, 0, 1, False, XA_WINDOW,
                              &actual, &format, &n, &bytes, &p) == Success &&
           actual == XA_WINDOW && format == 32 && n == 1 && *(Window *)p == w;
  if (p) XFree(p);
  return ok;
}

static int wait_active(Window w, unsigned ms) {
  unsigned elapsed = 0;
  while (elapsed < ms) {
    XSync(dpy, False);
    if (active_is(w)) return 1;
    usleep(10000);
    elapsed += 10;
  }
  return 0;
}

static int wait_geometry(Window w, XWindowAttributes *old, int changed,
                         unsigned ms) {
  unsigned elapsed = 0;
  while (elapsed < ms) {
    XWindowAttributes a;
    XSync(dpy, False);
    if (XGetWindowAttributes(dpy, w, &a)) {
      int differs = a.x != old->x || a.y != old->y || a.width != old->width ||
                    a.height != old->height;
      if (differs == changed) return 1;
    }
    usleep(10000);
    elapsed += 10;
  }
  return 0;
}

static int take_focus_seen(Window w, unsigned ms) {
  unsigned elapsed = 0;
  while (elapsed < ms) {
    while (XPending(dpy)) {
      XEvent e;
      XNextEvent(dpy, &e);
      if (e.type == ClientMessage && e.xclient.window == w &&
          e.xclient.message_type == a_protocols && e.xclient.format == 32 &&
          (Atom)e.xclient.data.l[0] == a_take_focus)
        return 1;
    }
    usleep(10000);
    elapsed += 10;
  }
  return 0;
}

static int click_once(Window w) {
  XWindowAttributes a;
  int presses = 0;
  unsigned elapsed = 0;
  if (!XGetWindowAttributes(dpy, w, &a)) return 0;
  XTestFakeMotionEvent(dpy, -1, a.x + a.width / 2, a.y + a.height / 2, 0);
  XTestFakeButtonEvent(dpy, 1, True, 0);
  XFlush(dpy);
  while (elapsed < 1500) {
    while (XPending(dpy)) {
      XEvent e;
      XNextEvent(dpy, &e);
      if (e.type == ButtonPress && e.xbutton.window == w) {
        presses++;
        /* A click alone must activate the client, without a second request. */
      }
    }
    if (presses > 1) return 0;
    if (presses == 1 && active_is(w)) break;
    usleep(10000);
    elapsed += 10;
  }
  XTestFakeButtonEvent(dpy, 1, False, 0);
  XFlush(dpy);
  Window focus;
  int revert;
  XGetInputFocus(dpy, &focus, &revert);
  return presses == 1 && focus == w && wait_active(w, 1000);
}

static void moveresize(Window w, int direction, int x, int y) {
  XTestFakeMotionEvent(dpy, -1, x, y, 0);
  XTestFakeButtonEvent(dpy, 1, True, 0);
  XSync(dpy, False);
  XUngrabPointer(dpy, CurrentTime);
  XClientMessageEvent e;
  memset(&e, 0, sizeof e);
  e.type = ClientMessage;
  e.window = w;
  e.message_type = a_move;
  e.format = 32;
  e.data.l[0] = x;
  e.data.l[1] = y;
  e.data.l[2] = direction;
  e.data.l[3] = 1; /* left button, as required by the EWMH protocol */
  e.data.l[4] = 1; /* source indication: application */
  XSendEvent(dpy, root, False,
             SubstructureRedirectMask | SubstructureNotifyMask,
             (XEvent *)&e);
  XFlush(dpy);
  usleep(100000);
  XTestFakeMotionEvent(dpy, -1, x + 40, y + 30, 0);
  XFlush(dpy);
}

int main(void) {
  int sw, sh;
  Window w1, w2;
  XSetWindowAttributes attrs;
  XClassHint class_hint = { (char *)"SpuiWmTest", (char *)"SpuiWmTest" };
  XWMHints hints;
  Atom protocols[1];
  XWindowAttributes original;
  int x2;

  dpy = XOpenDisplay(NULL);
  if (!dpy) return fail("cannot open DISPLAY");
  root = DefaultRootWindow(dpy);
  sw = DisplayWidth(dpy, DefaultScreen(dpy));
  sh = DisplayHeight(dpy, DefaultScreen(dpy));
  a_active = XInternAtom(dpy, "_NET_ACTIVE_WINDOW", False);
  a_move = XInternAtom(dpy, "_NET_WM_MOVERESIZE", False);
  a_supported = XInternAtom(dpy, "_NET_SUPPORTED", False);
  a_protocols = XInternAtom(dpy, "WM_PROTOCOLS", False);
  a_take_focus = XInternAtom(dpy, "WM_TAKE_FOCUS", False);
  if (!has_supported(a_active) || !has_supported(a_move))
    return fail("_NET_SUPPORTED lacks required EWMH atoms");

  attrs.event_mask = StructureNotifyMask | FocusChangeMask | ButtonPressMask;
  w1 = XCreateWindow(dpy, root, sw / 8, sh / 8, 220, 150, 0,
                     CopyFromParent, InputOutput, CopyFromParent, CWEventMask,
                     &attrs);
  x2 = sw - sw / 8 - 220;
  if (x2 < 0) x2 = 0;
  w2 = XCreateWindow(dpy, root, x2, sh / 3, 220, 150, 0,
                     CopyFromParent, InputOutput, CopyFromParent, CWEventMask,
                     &attrs);
  if (!w1 || !w2) return fail("cannot create test windows");
  XStoreName(dpy, w1, "spui wm test one");
  XStoreName(dpy, w2, "spui wm test two");
  XSetClassHint(dpy, w1, &class_hint);
  XSetClassHint(dpy, w2, &class_hint);
  protocols[0] = a_take_focus;
  XSetWMProtocols(dpy, w1, protocols, 1);
  XSetWMProtocols(dpy, w2, protocols, 1);
  memset(&hints, 0, sizeof hints);
  hints.flags = InputHint;
  hints.input = True;
  XSetWMHints(dpy, w1, &hints);
  XSetWMHints(dpy, w2, &hints);
  XMapWindow(dpy, w1);
  XMapWindow(dpy, w2);
  XSync(dpy, False);
  usleep(150000);
  XMoveWindow(dpy, w1, 100, 100);
  XMoveWindow(dpy, w2, sw - 320, 100);
  XSync(dpy, False);
  int placed = 0;
  for (int i = 0; i < 400; i++) {
    XWindowAttributes other;
    if (XGetWindowAttributes(dpy, w1, &original) &&
        XGetWindowAttributes(dpy, w2, &other) &&
        original.x == 100 && original.y == 100 && other.x == sw - 320) {
      placed = 1;
      break;
    }
    usleep(10000);
  }
  if (!placed) return fail("window placement did not settle");
  message(w1, a_active, 1, CurrentTime, 0);
  if (!wait_active(w1, 1500)) return fail("cannot activate first client");
  while (XPending(dpy)) { XEvent event; XNextEvent(dpy, &event); }
  message(w2, a_active, 1, CurrentTime, 0);
  if (!wait_active(w2, 1500)) return fail("_NET_ACTIVE_WINDOW targeted wrong window");
  if (!take_focus_seen(w2, 500)) return fail("missing WM_TAKE_FOCUS");
  if (!click_once(w1)) return fail("click was not focused/replayed exactly once");

  /* Use real, post-decoration coordinates and leave enough room on-screen. */
  int mx = original.x + original.width / 2 + 70;
  int my = original.y + original.height / 2 + 50;
  if (mx < 1) mx = 1;
  if (my < 1) my = 1;
  if (mx >= sw) mx = sw - 1;
  if (my >= sh) my = sh - 1;
  moveresize(w1, 8, mx, my);
  if (!wait_geometry(w1, &original, 1, 1200)) return fail("move had no effect");
  XWindowAttributes moved;
  if (!XGetWindowAttributes(dpy, w1, &moved) || moved.x != original.x + 40 || moved.y != original.y + 30) return fail("wrong move delta");
  message(w1, a_move, mx, my, 11);
  if (!wait_geometry(w1, &original, 0, 1200)) return fail("move cancel did not restore geometry");

  XTestFakeButtonEvent(dpy, 1, False, 0);
  int rx = original.x + original.width - 2;
  int ry = original.y + original.height - 2;
  if (rx >= sw) rx = sw - 2;
  if (ry >= sh) ry = sh - 2;
  if (rx <= original.x) rx = original.x + 1;
  if (ry <= original.y) ry = original.y + 1;
  moveresize(w1, 4, rx, ry);
  if (!wait_geometry(w1, &original, 1, 1200)) return fail("resize had no effect");
  if (!XGetWindowAttributes(dpy, w1, &moved) || moved.width != original.width + 40 || moved.height != original.height + 30) return fail("wrong resize delta");
  message(w1, a_move, rx, ry, 11);
  if (!wait_geometry(w1, &original, 0, 1200)) return fail("resize cancel did not restore geometry");

  XTestFakeButtonEvent(dpy, 1, False, 0);
  moveresize(w1, 8, mx, my);
  XTestFakeButtonEvent(dpy, 1, False, 0);
  XFlush(dpy);
  if (!wait_geometry(w1, &original, 1, 1200)) return fail("release did not commit move");
  Atom extents = XInternAtom(dpy, "_NET_FRAME_EXTENTS", False);
  Atom actual;
  int format;
  unsigned long count, after;
  unsigned char *data = NULL;
  if (XGetWindowProperty(dpy, w1, extents, 0, 4, False, XA_CARDINAL,
                         &actual, &format, &count, &after, &data) != Success ||
      actual != XA_CARDINAL || format != 32 || count != 4 ||
      ((unsigned long *)data)[2] < 10)
    return fail("missing server-side frame extents");
  int title_height = ((unsigned long *)data)[2];
  XFree(data);
  if (!XGetWindowAttributes(dpy, w1, &original)) return fail("cannot read framed client");
  int tx = original.x + 35, ty = original.y - title_height / 2;
  XTestFakeMotionEvent(dpy, -1, tx, ty, 0);
  XTestFakeButtonEvent(dpy, 1, True, 0);
  XFlush(dpy);
  usleep(120000);
  XTestFakeMotionEvent(dpy, -1, tx + 55, ty + 35, 0);
  XTestFakeButtonEvent(dpy, 1, False, 0);
  XFlush(dpy);
  if (!wait_geometry(w1, &original, 1, 1500) ||
      !XGetWindowAttributes(dpy, w1, &moved) ||
      moved.x != original.x + 55 || moved.y != original.y + 35)
    return fail("server-side titlebar drag had no effect");

  // GTK CSD clients may advertise custom extents after mapping.
  Atom gtk_frame = XInternAtom(dpy, "_GTK_FRAME_EXTENTS", False);
  unsigned long csd[] = {5, 5, 5, 5};
  XChangeProperty(dpy, w1, gtk_frame, XA_CARDINAL, 32, PropModeReplace,
                  (unsigned char *)csd, 4);
  int removed = 0;
  for (int i = 0; i < 150; i++) {
    data = NULL;
    if (XGetWindowProperty(dpy, w1, extents, 0, 4, False, XA_CARDINAL,
                           &actual, &format, &count, &after, &data) == Success &&
        format == 32 && count == 4)
      removed = !((unsigned long *)data)[2];
    if (data) XFree(data);
    if (removed) break;
    usleep(10000);
  }
  if (!removed) return fail("GTK CSD retained a duplicate frame");
  XDestroyWindow(dpy, w1);
  XDestroyWindow(dpy, w2);
  XCloseDisplay(dpy);
  puts("SPUI_WM_OK");
  return 0;
}
