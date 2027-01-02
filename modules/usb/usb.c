/*
 *
 *       modules/usb/usb.c
 *       USB stack module: xHCI host controller, USB hubs & recursive
 *       enumeration, boot/report-protocol HID, multi-LUN Bulk-Only mass
 *       storage, and xHCI isochronous transfer streams
 *
 *       2026/11/15 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

/*
 * The driver uses only the module HAL (modules/include/spk/module.h):
 * PCI/MSI/DMA/MMIO for the controller, completions and mutexes for waiting,
 * and the input and block device classes for what it finds.
 *
 * Everything that waits is interrupt driven: commands and transfers sleep on
 * a completion that the event-ring handler signals; port resets wait for the
 * port status change event. HID interrupt endpoints are re-armed directly
 * from the interrupt handler. Root and hub hot-plug run on the kernel work
 * queue.
 *
 * References: xHCI 1.2 (Intel), USB 2.0 ch. 9 & ch. 11, USB 3.0 ch. 10,
 * HID 1.11 (Report Descriptors & Appendix B boot protocol), USB Mass Storage
 * Bulk-Only Transport 1.0, SCSI SPC-3 / SBC-3.
 */

#include <spk/module.h>

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
typedef signed int s32;

#define EIO 5
#define ENOMEM 12
#define EBUSY 16
#define ENODEV 19
#define EINVAL 22
#define ETIMEDOUT 110

/* ---- xHCI register layout ------------------------------------------- */
#define CAP_CAPLENGTH 0x00
#define CAP_HCSPARAMS1 0x04
#define CAP_HCSPARAMS2 0x08
#define CAP_HCCPARAMS1 0x10
#define CAP_DBOFF 0x14
#define CAP_RTSOFF 0x18
#define CAP_HCCPARAMS2 0x1c

#define OP_USBCMD 0x00
#define OP_USBSTS 0x04
#define OP_CRCR 0x18
#define OP_DCBAAP 0x30
#define OP_CONFIG 0x38
#define OP_PORTSC(n) (0x400 + 0x10 * ((n) - 1))

#define CMD_RS (1u << 0)
#define CMD_HCRST (1u << 1)
#define CMD_INTE (1u << 2)
#define STS_HCH (1u << 0)
#define STS_EINT (1u << 3)
#define STS_CNR (1u << 11)

#define PORT_CCS (1u << 0)
#define PORT_PED (1u << 1)
#define PORT_PR (1u << 4)
#define PORT_CSC (1u << 17)
#define PORT_PEC (1u << 18)
#define PORT_WRC (1u << 19)
#define PORT_OCC (1u << 20)
#define PORT_PRC (1u << 21)
#define PORT_PLC (1u << 22)
#define PORT_CEC (1u << 23)
#define PORT_CHANGES (PORT_CSC | PORT_PEC | PORT_WRC | PORT_OCC | PORT_PRC | PORT_PLC | PORT_CEC)
/* Bits that keep their value when written back (Linux XHCI_PORT_RO|RWS). */
#define PORT_PRESERVE ((1u << 0) | (1u << 3) | (0xfu << 10) | (1u << 30) | (0xfu << 5) | \
                       (1u << 9) | (3u << 14) | (7u << 25))

#define RT_MFINDEX 0x00
#define IR_IMAN 0x20
#define IR_IMOD 0x24
#define IR_ERSTSZ 0x28
#define IR_ERSTBA 0x30
#define IR_ERDP 0x38
#define IMAN_IP (1u << 0)
#define IMAN_IE (1u << 1)
#define ERDP_EHB (1u << 3)

/* ---- USB speeds & xHCI endpoint types ------------------------------- */
#define USB_SPEED_FULL 1u
#define USB_SPEED_LOW 2u
#define USB_SPEED_HIGH 3u
#define USB_SPEED_SUPER 4u

#define EP_TYPE_ISOCH_OUT 1u
#define EP_TYPE_BULK_OUT 2u
#define EP_TYPE_INT_OUT 3u
#define EP_TYPE_CONTROL 4u
#define EP_TYPE_ISOCH_IN 5u
#define EP_TYPE_BULK_IN 6u
#define EP_TYPE_INT_IN 7u

/* ---- TRBs & completion codes ---------------------------------------- */
#define TRB_NORMAL 1u
#define TRB_SETUP 2u
#define TRB_DATA 3u
#define TRB_STATUS 4u
#define TRB_ISOCH 5u
#define TRB_LINK 6u
#define TRB_ENABLE_SLOT 9u
#define TRB_DISABLE_SLOT 10u
#define TRB_ADDRESS_DEVICE 11u
#define TRB_CONFIGURE_EP 12u
#define TRB_EVALUATE_CONTEXT 13u
#define TRB_RESET_EP 14u
#define TRB_SET_TR_DEQUEUE 16u
#define TRB_TRANSFER_EVENT 32u
#define TRB_COMMAND_COMPLETION 33u
#define TRB_PORT_STATUS_CHANGE 34u

#define TRB_CYCLE (1u << 0)
#define TRB_TC (1u << 1) /* link: toggle cycle */
#define TRB_ISP (1u << 2)
#define TRB_IOC (1u << 5)
#define TRB_IDT (1u << 6)
#define TRB_DIR_IN (1u << 16)
#define TRB_SIA (1u << 31) /* isoch: start isoch ASAP */
#define TRB_TYPE(t) ((u32)(t) << 10)

#define CC_SUCCESS 1
#define CC_USB_TRANSACTION_ERROR 4
#define CC_STALL 6
#define CC_SHORT_PACKET 13
#define CC_MISSED_SERVICE 23
#define CC_RING_OVERRUN 25
#define CC_RING_UNDERRUN 26

/* ---- Hub class constants -------------------------------------------- */
#define USB_DESC_HUB 0x29u
#define USB_DESC_SS_HUB 0x2au
#define HUB_REQ_SET_DEPTH 12u

#define HUB_FEAT_C_HUB_LOCAL_POWER 0u
#define HUB_FEAT_C_HUB_OVER_CURRENT 1u
#define HUB_FEAT_PORT_RESET 4u
#define HUB_FEAT_PORT_POWER 8u
#define HUB_FEAT_C_PORT_CONNECTION 16u
#define HUB_FEAT_C_PORT_ENABLE 17u
#define HUB_FEAT_C_PORT_SUSPEND 18u
#define HUB_FEAT_C_PORT_OVER_CURRENT 19u
#define HUB_FEAT_C_PORT_RESET 20u
#define HUB_FEAT_C_PORT_LINK_STATE 25u
#define HUB_FEAT_C_PORT_CONFIG_ERROR 26u
#define HUB_FEAT_C_BH_PORT_RESET 29u

#define HUB_PORT_STAT_CONNECTION 0x0001u
#define HUB_PORT_STAT_ENABLE 0x0002u
#define HUB_PORT_STAT_RESET 0x0010u
#define HUB_PORT_STAT_LOW_SPEED 0x0200u
#define HUB_PORT_STAT_HIGH_SPEED 0x0400u

#define HUB_PORT_CHG_CONNECTION 0x0001u
#define HUB_PORT_CHG_ENABLE 0x0002u
#define HUB_PORT_CHG_SUSPEND 0x0004u
#define HUB_PORT_CHG_OVER_CURRENT 0x0008u
#define HUB_PORT_CHG_RESET 0x0010u
#define HUB_PORT_CHG_BH_RESET 0x0020u
#define HUB_PORT_CHG_LINK_STATE 0x0040u
#define HUB_PORT_CHG_CONFIG_ERR 0x0080u

/* ---- Limits --------------------------------------------------------- */
#define RING_TRBS 256 /* one 4 KiB page; the last TRB is the link */
#define MAX_SLOTS 32
#define MAX_PORTS 32
#define MAX_HUB_PORTS 16
#define MAX_HUB_DEPTH 5
#define MAX_HIDS 4
#define MAX_HID_FIELDS 64
#define MAX_MSC_LUNS 8
#define MAX_ISOCH_DESC 8
#define MAX_ISOCH_STREAMS 2
#define ISOCH_MAX_PENDING 16
#define BOUNCE_SIZE 65536

/* ---- Linux evdev input codes ---------------------------------------- */
#define BTN_LEFT 0x110u
#define BTN_RIGHT 0x111u
#define BTN_MIDDLE 0x112u
#define BTN_SIDE 0x113u
#define BTN_EXTRA 0x114u
#define BTN_FORWARD 0x115u
#define BTN_BACK 0x116u
#define BTN_TASK 0x117u
#define BTN_TOOL_FINGER 0x145u
#define BTN_TOOL_QUINTTAP 0x148u
#define BTN_TOUCH 0x14au
#define BTN_TOOL_DOUBLETAP 0x14du
#define BTN_TOOL_TRIPLETAP 0x14eu
#define BTN_TOOL_QUADTAP 0x14fu

#define REL_X 0x00u
#define REL_Y 0x01u
#define REL_Z 0x02u
#define REL_HWHEEL 0x06u
#define REL_WHEEL 0x08u

#define ABS_X 0x00u
#define ABS_Y 0x01u
#define ABS_Z 0x02u
#define ABS_PRESSURE 0x18u

/* ---- Core structures ------------------------------------------------ */
struct trb {
    u32 p0, p1, status, control;
};

struct ring {
    volatile struct trb *trbs;
    u64 dma;
    unsigned int enqueue;
    u32 cycle;
};

struct transfer {
    struct spk_completion *done;
    volatile int cc;
    volatile u32 residue;
};

struct device;
struct usb_isoch_stream;

struct usb_isoch_info {
    u8 interface;
    u8 alt_setting;
    u8 klass;    /* 0x01 Audio, 0x0E Video */
    u8 subclass; /* 0x02 AudioStreaming / VideoStreaming */
    u8 ep_addr;
    u8 interval;
    u16 max_packet;
    u8 max_burst;
    u8 mult;
    u32 max_esit;
};

struct usb_isoch_packet {
    u64 trb_dma;
    u32 req_len;
    u32 actual_len;
    int cc;
    int done;
};

struct usb_isoch_stream {
    int open;
    struct device *dev;
    struct endpoint *ep;
    struct usb_isoch_info info;
    u16 next_frame;
    int needs_resync;
    u32 completed_count;
    u32 missed_count;
    u32 overrun_count;
    u32 underrun_count;
    spk_spinlock lock;
    unsigned int head;
    unsigned int tail;
    unsigned int inflight;
    struct usb_isoch_packet pkts[ISOCH_MAX_PENDING];
};

struct usb_isoch_ops {
    int (*open)(struct device *dev, const struct usb_isoch_info *info,
                struct usb_isoch_stream *stream);
    int (*submit)(struct usb_isoch_stream *stream, u64 dma, unsigned int length, int sia,
                  u16 frame_id);
    int (*poll)(struct usb_isoch_stream *stream, unsigned int *actual_len, int *cc_out);
    void (*close)(struct usb_isoch_stream *stream);
};

struct endpoint {
    int active;
    unsigned int dci;
    u8 address;
    unsigned int max_packet;
    struct ring ring;
    struct transfer xfer;
    struct device *owner;
    int hid; /* index into owner->hid, or -1 */
    int is_hub;
    struct usb_isoch_stream *isoch_stream;
};

enum hid_kind { HID_NONE, HID_KEYBOARD, HID_MOUSE, HID_REPORT };

enum hid_field_kind {
    HF_NONE = 0,
    HF_BUTTONS,
    HF_REL_AXIS,
    HF_ABS_AXIS,
    HF_KEY_BITMAP,
    HF_KEY_ARRAY,
    HF_DIG_TIP,
    HF_DIG_CONTACT,
};

struct hid_field {
    u8 kind;
    u8 report_id;
    u16 bit_offset;
    u8 bit_size;
    u16 count;
    u8 is_signed;
    u8 is_relative;
    u16 usage_page;
    u32 usage_base;
    u16 ev_code;
    s32 logical_min;
    s32 logical_max;
};

struct hid {
    enum hid_kind kind;
    u8 subclass;
    u8 protocol;
    u16 desc_len;
    struct endpoint *ep;
    u8 *buffer;
    u64 buffer_dma;
    unsigned int buffer_len;
    u8 previous[8];
    u8 prev_keys[32]; /* 256-bit key state bitmap for generic report keyboards */
    u16 prev_buttons;
    u8 prev_tip;
    u8 prev_contacts;
    int has_report_ids;
    int has_keyboard;
    int has_mouse;
    int has_touchpad;
    int has_abs;
    int has_hwheel;
    int has_contact_count;
    unsigned int max_buttons;
    unsigned int max_key_array;
    int has_nkro;
    struct hid_field *fields;
    unsigned int num_fields;
    unsigned int err_count;
    struct spk_input_dev *input;
};

struct msc_lun {
    int active;
    u8 lun;
    struct device *dev;
    u32 block_size;
    u64 blocks;
    struct spk_blkdev *blkdev;
};

struct msc {
    int active;
    unsigned int interface;
    struct endpoint *in, *out;
    struct spk_mutex *lock;
    u8 *buffer; /* BOUNCE_SIZE, also used for CBW/CSW */
    u64 buffer_dma;
    u32 tag;
    unsigned int max_lun;
    struct msc_lun luns[MAX_MSC_LUNS];
};

struct hub {
    unsigned int num_ports;
    u16 characteristics;
    u8 pwr_on_2_pwr_good;
    u8 hdr_dec_lat;
    int mtt;
    struct endpoint *ep;
    u8 *status_buf;
    u64 status_dma;
    unsigned int status_len;
    volatile u32 pending_ports;
    volatile int pending_hub_status;
    unsigned int err_count;
    struct device *children[MAX_HUB_PORTS + 1];
};

struct device {
    int present;
    unsigned int slot, port, root_port, route, depth, speed;
    unsigned int tt_slot, tt_port, tt_mtt;
    u8 dev_class, dev_subclass, dev_proto;
    u16 vendor, product;
    int is_hub;
    void *out_ctx, *in_ctx;
    u64 out_ctx_dma, in_ctx_dma;
    u8 *control_buffer; /* 4 KiB for descriptors */
    u64 control_dma;
    struct spk_mutex *control_lock;
    struct endpoint ep[32]; /* by DCI; ep[1] is the default control pipe */
    struct hid hid[MAX_HIDS];
    struct msc msc;
    struct hub hub;
    struct usb_isoch_info isoch_eps[MAX_ISOCH_DESC];
    unsigned int isoch_count;
    struct usb_isoch_stream *isoch_streams[MAX_ISOCH_STREAMS];
    char phys[64];
};

static struct {
    struct spk_pci_device *pci;
    volatile u8 *base;
    unsigned long base_len;
    volatile u8 *op, *rt, *db;
    unsigned int max_slots, max_ports, csz;
    int lec; /* Large ESIT Payload Capability (HCCPARAMS2 bit 5) */
    volatile u64 *dcbaa;
    u64 dcbaa_dma;
    u64 *scratch_array;
    u64 scratch_array_dma;
    unsigned int scratch_count;
    struct ring command;
    volatile struct trb *events;
    u64 events_dma;
    unsigned int event_dequeue;
    u32 event_cycle;
    u64 *erst;
    u64 erst_dma;
    struct spk_mutex *command_lock;
    struct spk_completion *command_done;
    volatile int command_cc;
    volatile u32 command_slot;
    struct spk_completion *port_done[MAX_PORTS + 1];
    struct spk_mutex *topology_lock;
    struct device *by_slot[MAX_SLOTS + 1];
    struct device *by_port[MAX_PORTS + 1];
    volatile u64 pending_ports; /* bitmap of root ports with unhandled changes */
    volatile u64 pending_hubs;  /* bitmap of hub slots with unhandled changes */
    spk_spinlock pending_lock;
    const struct usb_isoch_ops *isoch_ops;
    int irq_mode; /* 1 MSI, 2 INTx */
    int shutting_down;
} hc;

/* ---- MMIO & DMA helpers ---------------------------------------------- */
static u32 rd(volatile u8 *base, u32 offset) { return spk_readl(base + offset); }
static void wr(volatile u8 *base, u32 offset, u32 value) { spk_writel(value, base + offset); }
static void wr64(volatile u8 *base, u32 offset, u64 value)
{
    wr(base, offset, (u32)value);
    wr(base, offset + 4, (u32)(value >> 32));
}

static int wait_bits(volatile u8 *base, u32 offset, u32 mask, u32 want, unsigned int ms)
{
    /* Controller handshakes (reset, halt) have no completion interrupt. */
    for (unsigned int i = 0; i <= ms; i++) {
        if ((rd(base, offset) & mask) == want)
            return 0;
        spk_msleep(1);
    }
    return -ETIMEDOUT;
}

static void *dma_alloc(unsigned long size, unsigned long align, u64 *dma)
{
    return spk_dma_alloc_coherent(size, align, dma);
}

static u16 xhci_current_frame(void)
{
    return (u16)((rd(hc.rt, RT_MFINDEX) >> 3) & 0x7ffu);
}

/* ---- rings ------------------------------------------------------------ */
static int ring_init(struct ring *ring)
{
    ring->trbs = dma_alloc(RING_TRBS * sizeof(struct trb), 64, &ring->dma);
    if (!ring->trbs)
        return -ENOMEM;
    ring->enqueue = 0;
    ring->cycle = 1;
    volatile struct trb *link = &ring->trbs[RING_TRBS - 1];
    link->p0 = (u32)ring->dma;
    link->p1 = (u32)(ring->dma >> 32);
    link->status = 0;
    link->control = TRB_TYPE(TRB_LINK) | TRB_TC; /* cycle set when reached */
    return 0;
}

static void ring_free(struct ring *ring)
{
    if (ring->trbs)
        spk_dma_free_coherent((void *)ring->trbs, RING_TRBS * sizeof(struct trb));
    ring->trbs = 0;
}

/* Queue one TRB; the cycle bit is written last so the controller never
 * sees a half-built TRB. Returns the TRB's bus address. */
static u64 ring_push(struct ring *ring, u32 p0, u32 p1, u32 status, u32 control)
{
    volatile struct trb *trb = &ring->trbs[ring->enqueue];
    u64 address = ring->dma + (u64)ring->enqueue * sizeof(struct trb);
    trb->p0 = p0;
    trb->p1 = p1;
    trb->status = status;
    spk_mb();
    trb->control = (control & ~TRB_CYCLE) | ring->cycle;
    ring->enqueue++;
    if (ring->enqueue == RING_TRBS - 1) {
        volatile struct trb *link = &ring->trbs[RING_TRBS - 1];
        /* Chain the link when the TD continues past it. */
        u32 chain = control & (1u << 4);
        spk_mb();
        link->control = TRB_TYPE(TRB_LINK) | TRB_TC | chain | ring->cycle;
        ring->enqueue = 0;
        ring->cycle ^= 1;
    }
    return address;
}

static void doorbell(unsigned int slot, unsigned int target)
{
    spk_mb();
    wr(hc.db, 4 * slot, target);
}

/* ---- contexts ---------------------------------------------------------- */
static volatile u32 *in_ctrl(struct device *dev) { return (volatile u32 *)dev->in_ctx; }
static volatile u32 *in_slot(struct device *dev)
{
    return (volatile u32 *)((u8 *)dev->in_ctx + hc.csz);
}
static volatile u32 *in_ep(struct device *dev, unsigned int dci)
{
    return (volatile u32 *)((u8 *)dev->in_ctx + hc.csz * (dci + 1));
}

static void fill_slot_context(struct device *dev, unsigned int max_dci)
{
    volatile u32 *slot = in_slot(dev);
    for (unsigned int i = 0; i < hc.csz / 4; i++)
        slot[i] = 0;
    u32 dw0 = (dev->route & 0xfffffu) | ((dev->speed & 0xfu) << 20) | ((max_dci & 0x1fu) << 27);
    if (dev->is_hub)
        dw0 |= 1u << 26; /* Hub */
    if ((dev->is_hub && dev->hub.mtt) || dev->tt_mtt)
        dw0 |= 1u << 25; /* MTT */
    u32 dw1 = (dev->root_port & 0xffu) << 16;
    if (dev->is_hub)
        dw1 |= (dev->hub.num_ports & 0xffu) << 24;
    u32 dw2 = 0;
    if (dev->tt_slot)
        dw2 |= (dev->tt_slot & 0xffu) | ((dev->tt_port & 0xffu) << 8);
    if (dev->is_hub && dev->speed == USB_SPEED_HIGH)
        dw2 |= (((u32)dev->hub.characteristics >> 5) & 0x3u) << 16; /* TTT */
    slot[0] = dw0;
    slot[1] = dw1;
    slot[2] = dw2;
    slot[3] = 0;
}

/* ---- event handling (interrupt context) ------------------------------- */
static void hid_report(struct device *dev, struct hid *hid, unsigned int length);
static void hid_rearm(struct device *dev, struct hid *hid);
static void hub_rearm(struct device *dev);
static void isoch_handle_event(struct usb_isoch_stream *stream, u64 trb_dma, int cc, u32 residue);
static void port_work(void *unused);

static void handle_transfer_event(volatile struct trb *event)
{
    unsigned int slot = event->control >> 24;
    unsigned int dci = (event->control >> 16) & 0x1f;
    int cc = (int)(event->status >> 24);
    u32 residue = event->status & 0xffffffu;
    if (slot == 0 || slot > MAX_SLOTS || !hc.by_slot[slot])
        return;
    struct device *dev = hc.by_slot[slot];
    if (dci >= 32)
        return;
    struct endpoint *ep = &dev->ep[dci];
    if (!ep->active)
        return;
    if (ep->isoch_stream) {
        u64 trb_dma = (u64)event->p0 | ((u64)event->p1 << 32);
        isoch_handle_event(ep->isoch_stream, trb_dma, cc, residue);
        return;
    }
    if (ep->is_hub) {
        if (cc == CC_SUCCESS || cc == CC_SHORT_PACKET) {
            dev->hub.err_count = 0;
            unsigned int actual = residue <= ep->max_packet ? ep->max_packet - residue : 0;
            if (actual > dev->hub.status_len)
                actual = dev->hub.status_len;
            u32 port_mask = 0;
            for (unsigned int p = 1; p <= dev->hub.num_ports && p <= MAX_HUB_PORTS; p++) {
                unsigned int byte_idx = p >> 3;
                unsigned int bit_idx = p & 7u;
                if (byte_idx < actual && (dev->hub.status_buf[byte_idx] & (1u << bit_idx)))
                    port_mask |= 1u << p;
            }
            int hub_chg = actual > 0 && (dev->hub.status_buf[0] & 1u) != 0;
            if (port_mask || hub_chg) {
                unsigned long flags = spk_spin_lock_irqsave(&hc.pending_lock);
                int idle = (hc.pending_ports == 0 && hc.pending_hubs == 0);
                dev->hub.pending_ports |= port_mask;
                if (hub_chg)
                    dev->hub.pending_hub_status = 1;
                hc.pending_hubs |= 1ull << dev->slot;
                spk_spin_unlock_irqrestore(&hc.pending_lock, flags);
                if (idle && !hc.shutting_down)
                    spk_work_schedule(port_work, 0);
            } else if (!hc.shutting_down && dev->present) {
                hub_rearm(dev);
            }
        } else if (++dev->hub.err_count < 4 && !hc.shutting_down && dev->present) {
            hub_rearm(dev);
        }
        return;
    }
    if (ep->hid >= 0 && ep->hid < MAX_HIDS) {
        struct hid *hid = &dev->hid[ep->hid];
        if (cc == CC_SUCCESS || cc == CC_SHORT_PACKET) {
            hid->err_count = 0;
            unsigned int actual = residue <= ep->max_packet ? ep->max_packet - residue : 0;
            if (actual > hid->buffer_len)
                actual = hid->buffer_len;
            hid_report(dev, hid, actual);
            if (!hc.shutting_down && dev->present)
                hid_rearm(dev, hid);
        } else if (++hid->err_count < 4 && !hc.shutting_down && dev->present) {
            hid_rearm(dev, hid);
        }
        return;
    }
    ep->xfer.cc = cc;
    ep->xfer.residue = residue;
    spk_complete(ep->xfer.done);
}

static void process_events(void)
{
    for (;;) {
        volatile struct trb *event = &hc.events[hc.event_dequeue];
        if ((event->control & TRB_CYCLE) != hc.event_cycle)
            break;
        unsigned int type = (event->control >> 10) & 0x3fu;
        switch (type) {
        case TRB_COMMAND_COMPLETION:
            hc.command_cc = (int)(event->status >> 24);
            hc.command_slot = event->control >> 24;
            spk_complete(hc.command_done);
            break;
        case TRB_TRANSFER_EVENT:
            handle_transfer_event(event);
            break;
        case TRB_PORT_STATUS_CHANGE: {
            unsigned int port = event->p0 >> 24;
            if (port >= 1 && port <= hc.max_ports) {
                if (hc.port_done[port])
                    spk_complete(hc.port_done[port]);
                unsigned long flags = spk_spin_lock_irqsave(&hc.pending_lock);
                int idle = (hc.pending_ports == 0 && hc.pending_hubs == 0);
                hc.pending_ports |= 1ull << port;
                spk_spin_unlock_irqrestore(&hc.pending_lock, flags);
                if (idle && !hc.shutting_down)
                    spk_work_schedule(port_work, 0);
            }
            break;
        }
        default:
            break;
        }
        hc.event_dequeue++;
        if (hc.event_dequeue == RING_TRBS) {
            hc.event_dequeue = 0;
            hc.event_cycle ^= 1;
        }
    }
    wr64(hc.rt, IR_ERDP, (hc.events_dma + (u64)hc.event_dequeue * sizeof(struct trb)) | ERDP_EHB);
}

static void xhci_irq(int irq, void *data)
{
    (void)irq;
    (void)data;
    u32 status = rd(hc.op, OP_USBSTS);
    if (status & STS_EINT)
        wr(hc.op, OP_USBSTS, STS_EINT);
    u32 iman = rd(hc.rt, IR_IMAN);
    wr(hc.rt, IR_IMAN, iman | IMAN_IP | IMAN_IE);
    process_events();
}

/* ---- commands and transfers (process context) ------------------------- */
static int command(u32 p0, u32 p1, u32 control, unsigned int *slot_out)
{
    spk_mutex_lock(hc.command_lock);
    spk_completion_reinit(hc.command_done);
    ring_push(&hc.command, p0, p1, 0, control);
    doorbell(0, 0);
    int done = spk_wait_for_completion_timeout(hc.command_done, 2000);
    int cc = hc.command_cc;
    unsigned int slot = hc.command_slot;
    spk_mutex_unlock(hc.command_lock);
    if (!done) {
        spk_pr_warn("usb: command timed out");
        return -ETIMEDOUT;
    }
    if (cc != CC_SUCCESS) {
        spk_printk("usb: command type %u failed, completion code %d\n",
                   (control >> 10) & 0x3fu, cc);
        return -EIO;
    }
    if (slot_out)
        *slot_out = slot;
    return 0;
}

static int xhci_reset_ep(struct device *dev, struct endpoint *ep)
{
    command(0, 0, TRB_TYPE(TRB_RESET_EP) | (ep->dci << 16) | (dev->slot << 24), 0);
    u64 deq = (ep->ring.dma + (u64)ep->ring.enqueue * sizeof(struct trb)) | (ep->ring.cycle & 1u);
    return command((u32)deq, (u32)(deq >> 32),
                   TRB_TYPE(TRB_SET_TR_DEQUEUE) | (ep->dci << 16) | (dev->slot << 24), 0);
}

static int wait_transfer(struct endpoint *ep, unsigned int timeout_ms)
{
    if (!spk_wait_for_completion_timeout(ep->xfer.done, timeout_ms))
        return -ETIMEDOUT;
    if (ep->xfer.cc != CC_SUCCESS && ep->xfer.cc != CC_SHORT_PACKET)
        return -EIO;
    return 0;
}

/* Control transfer on the default pipe; data goes through control_buffer. */
static int control_transfer(struct device *dev, u8 request_type, u8 request, u16 value,
                            u16 index, u16 length, void *data)
{
    struct endpoint *ep = &dev->ep[1];
    int in = (request_type & 0x80u) != 0;
    if (length > 4096)
        return -EINVAL;
    spk_mutex_lock(dev->control_lock);
    if (length) {
        if (in)
            memset(dev->control_buffer, 0, length);
        else
            memcpy(dev->control_buffer, data, length);
    }
    spk_completion_reinit(ep->xfer.done);
    u32 trt = length ? (in ? 3u : 2u) : 0u;
    ring_push(&ep->ring, (u32)request_type | (u32)request << 8 | (u32)value << 16,
              (u32)index | (u32)length << 16, 8, TRB_TYPE(TRB_SETUP) | TRB_IDT | (trt << 16));
    if (length)
        ring_push(&ep->ring, (u32)dev->control_dma, (u32)(dev->control_dma >> 32), length,
                  TRB_TYPE(TRB_DATA) | (in ? TRB_DIR_IN : 0));
    ring_push(&ep->ring, 0, 0, 0,
              TRB_TYPE(TRB_STATUS) | TRB_IOC | ((length && in) ? 0 : TRB_DIR_IN));
    doorbell(dev->slot, 1);
    int error = wait_transfer(ep, 2000);
    if (error && ep->xfer.cc == CC_STALL)
        xhci_reset_ep(dev, ep);
    if (!error && in && length)
        memcpy(data, dev->control_buffer, length);
    spk_mutex_unlock(dev->control_lock);
    return error;
}

static int ep_clear_halt(struct device *dev, struct endpoint *ep)
{
    xhci_reset_ep(dev, ep);
    if (ep->dci != 1)
        return control_transfer(dev, 0x02, 0x01, 0, ep->address, 0, 0);
    return 0;
}

static int bulk_transfer(struct device *dev, struct endpoint *ep, u64 dma, unsigned int length,
                         unsigned int *actual)
{
    spk_completion_reinit(ep->xfer.done);
    ring_push(&ep->ring, (u32)dma, (u32)(dma >> 32), length,
              TRB_TYPE(TRB_NORMAL) | TRB_IOC | TRB_ISP);
    doorbell(dev->slot, ep->dci);
    int error = wait_transfer(ep, 10000);
    if (actual)
        *actual = error ? 0 : length - (ep->xfer.residue < length ? ep->xfer.residue : length);
    return error;
}

/* ---- endpoint setup ---------------------------------------------------- */
static int endpoint_init(struct device *dev, unsigned int dci, u8 address, unsigned int max_packet)
{
    struct endpoint *ep = &dev->ep[dci];
    if (ring_init(&ep->ring))
        return -ENOMEM;
    ep->xfer.done = spk_completion_alloc();
    if (!ep->xfer.done) {
        ring_free(&ep->ring);
        return -ENOMEM;
    }
    ep->dci = dci;
    ep->address = address;
    ep->max_packet = max_packet;
    ep->owner = dev;
    ep->hid = -1;
    ep->is_hub = 0;
    ep->isoch_stream = 0;
    ep->active = 1;
    return 0;
}

static void endpoint_free(struct endpoint *ep)
{
    if (!ep->active)
        return;
    ep->active = 0;
    ep->is_hub = 0;
    ep->isoch_stream = 0;
    ep->hid = -1;
    ring_free(&ep->ring);
    spk_completion_free(ep->xfer.done);
    ep->xfer.done = 0;
}

/* xHCI interval exponent (125 us units) from a descriptor bInterval (Interrupt). */
static unsigned int interval_exponent(unsigned int speed, unsigned int b_interval)
{
    if (b_interval == 0)
        b_interval = 1;
    if (speed >= USB_SPEED_HIGH) /* high/super speed: 2^(bInterval-1) microframes */
        return b_interval - 1 > 15 ? 15 : b_interval - 1;
    unsigned int frames = b_interval * 8, exponent = 0;
    while ((1u << (exponent + 1)) <= frames && exponent < 10)
        exponent++;
    return exponent < 3 ? 3 : exponent;
}

/* xHCI Table 6-12 interval exponent for Isochronous endpoints (FS/HS/SS). */
static unsigned int isoch_interval_exponent(unsigned int speed, unsigned int b_interval)
{
    if (b_interval < 1)
        b_interval = 1;
    if (b_interval > 16)
        b_interval = 16;
    if (speed >= USB_SPEED_HIGH)
        return b_interval - 1; /* 0..15: 2^(bInterval-1) * 125 us */
    unsigned int val = b_interval + 2; /* FS Isoch: 2^(bInterval-1) ms = 2^(bInterval+2) * 125 us */
    return val > 15 ? 15 : val;
}

static void fill_ep_context(struct device *dev, unsigned int dci, unsigned int type,
                            unsigned int max_packet, unsigned int interval, unsigned int max_burst)
{
    volatile u32 *ep = in_ep(dev, dci);
    for (unsigned int i = 0; i < hc.csz / 4; i++)
        ep[i] = 0;
    ep[0] = (interval & 0xffu) << 16;
    ep[1] = (3u << 1) | (type << 3) | ((max_burst & 0xffu) << 8) | (max_packet << 16);
    u64 dequeue = dev->ep[dci].ring.dma | 1u;
    ep[2] = (u32)dequeue;
    ep[3] = (u32)(dequeue >> 32);
    unsigned int average = type == EP_TYPE_CONTROL ? 8 : max_packet;
    u32 max_esit = (type == EP_TYPE_INT_OUT || type == EP_TYPE_INT_IN)
                       ? max_packet * (max_burst + 1u)
                       : 0u;
    if (max_esit > 0xffffu)
        max_esit = 0xffffu;
    ep[4] = average | (max_esit << 16);
}

static void fill_isoch_ep_context(struct device *dev, unsigned int dci, unsigned int type,
                                  unsigned int max_packet, unsigned int interval,
                                  unsigned int max_burst, unsigned int mult, u32 max_esit)
{
    volatile u32 *ep = in_ep(dev, dci);
    for (unsigned int i = 0; i < hc.csz / 4; i++)
        ep[i] = 0;
    if (max_esit == 0)
        max_esit = max_packet * (max_burst + 1u) * (mult + 1u);
    u32 dw0 = (interval & 0xffu) << 16;
    if (hc.lec) {
        /* Large ESIT Payload Capability: 24-bit Max ESIT, Mult must be 0. */
        dw0 |= ((max_esit >> 16) & 0xffu) << 24;
    } else {
        dw0 |= (mult & 0x3u) << 8;
        if (max_esit > 0xffffu)
            max_esit = 0xffffu;
    }
    ep[0] = dw0;
    /* CErr (bits 2:1) must be 0 for Isochronous endpoints (xHCI 6.2.3.4). */
    ep[1] = (type << 3) | ((max_burst & 0xffu) << 8) | ((max_packet & 0xffffu) << 16);
    u64 dequeue = dev->ep[dci].ring.dma | 1u;
    ep[2] = (u32)dequeue;
    ep[3] = (u32)(dequeue >> 32);
    u32 avg_trb = max_esit > 0xffffu ? 0xffffu : (max_esit ? max_esit : max_packet);
    ep[4] = (avg_trb & 0xffffu) | ((max_esit & 0xffffu) << 16);
}

static unsigned int device_max_dci(struct device *dev, unsigned int exclude_dci)
{
    unsigned int max_dci = 1;
    for (unsigned int dci = 2; dci < 32; dci++)
        if (dci != exclude_dci && dev->ep[dci].active)
            max_dci = dci;
    return max_dci;
}

/* ---- xHCI Isochronous stream helpers ---------------------------------- */
static void isoch_handle_event(struct usb_isoch_stream *stream, u64 trb_dma, int cc, u32 residue)
{
    unsigned long flags = spk_spin_lock_irqsave(&stream->lock);
    if (!stream->open) {
        spk_spin_unlock_irqrestore(&stream->lock, flags);
        return;
    }
    if (cc == CC_RING_OVERRUN) {
        stream->overrun_count++;
        stream->needs_resync = 1;
        spk_spin_unlock_irqrestore(&stream->lock, flags);
        return;
    }
    if (cc == CC_RING_UNDERRUN) {
        stream->underrun_count++;
        stream->needs_resync = 1;
        spk_spin_unlock_irqrestore(&stream->lock, flags);
        return;
    }
    struct usb_isoch_packet *match = 0;
    for (unsigned int i = 0; i < stream->inflight; i++) {
        unsigned int idx = (stream->head + i) % ISOCH_MAX_PENDING;
        struct usb_isoch_packet *p = &stream->pkts[idx];
        if (!p->done && trb_dma != 0 && p->trb_dma == trb_dma) {
            match = p;
            break;
        }
    }
    if (!match) {
        for (unsigned int i = 0; i < stream->inflight; i++) {
            unsigned int idx = (stream->head + i) % ISOCH_MAX_PENDING;
            struct usb_isoch_packet *p = &stream->pkts[idx];
            if (!p->done) {
                match = p;
                break;
            }
        }
    }
    if (match) {
        if (cc == CC_SUCCESS || cc == CC_SHORT_PACKET) {
            match->actual_len = residue <= match->req_len ? match->req_len - residue : 0;
            stream->completed_count++;
        } else if (cc == CC_MISSED_SERVICE) {
            match->actual_len = 0;
            stream->missed_count++;
            stream->needs_resync = 1;
        } else {
            match->actual_len = 0;
            stream->needs_resync = 1;
        }
        match->cc = cc;
        match->done = 1;
    }
    struct endpoint *ep = stream->ep;
    spk_spin_unlock_irqrestore(&stream->lock, flags);
    if (ep && ep->xfer.done)
        spk_complete(ep->xfer.done);
}

static int usb_isoch_stream_open(struct device *dev, const struct usb_isoch_info *info,
                                 struct usb_isoch_stream *stream)
{
    if (!dev || !dev->present || !info || !stream || info->max_packet == 0)
        return -EINVAL;
    unsigned int dci = (info->ep_addr & 0xfu) * 2u + ((info->ep_addr & 0x80u) ? 1u : 0u);
    if (dci < 2 || dci > 31 || dev->ep[dci].active)
        return -EBUSY;
    int slot_idx = -1;
    for (int i = 0; i < MAX_ISOCH_STREAMS; i++) {
        if (!dev->isoch_streams[i]) {
            slot_idx = i;
            break;
        }
    }
    if (slot_idx < 0)
        return -ENOMEM;
    /* Select the requested alternate setting carrying the Isoch endpoint. */
    int error = control_transfer(dev, 0x01, 0x0b, info->alt_setting, info->interface, 0, 0);
    if (error)
        return error;
    if (endpoint_init(dev, dci, info->ep_addr, info->max_packet)) {
        control_transfer(dev, 0x01, 0x0b, 0, info->interface, 0, 0);
        return -ENOMEM;
    }
    memset(stream, 0, sizeof(*stream));
    stream->dev = dev;
    stream->ep = &dev->ep[dci];
    stream->info = *info;
    stream->needs_resync = 1;
    stream->next_frame = (u16)((xhci_current_frame() + 4u) & 0x7ffu);
    stream->open = 1;
    dev->ep[dci].isoch_stream = stream;

    unsigned int ep_type = (info->ep_addr & 0x80u) ? EP_TYPE_ISOCH_IN : EP_TYPE_ISOCH_OUT;
    unsigned int interval = isoch_interval_exponent(dev->speed, info->interval);
    unsigned int max_dci = device_max_dci(dev, 0);
    fill_slot_context(dev, max_dci);
    fill_isoch_ep_context(dev, dci, ep_type, info->max_packet, interval, info->max_burst,
                          info->mult, info->max_esit);
    volatile u32 *ctrl = in_ctrl(dev);
    ctrl[0] = 0;
    ctrl[1] = 1u | (1u << dci);
    error = command((u32)dev->in_ctx_dma, (u32)(dev->in_ctx_dma >> 32),
                    TRB_TYPE(TRB_CONFIGURE_EP) | (dev->slot << 24), 0);
    if (error) {
        stream->open = 0;
        endpoint_free(&dev->ep[dci]);
        control_transfer(dev, 0x01, 0x0b, 0, info->interface, 0, 0);
        return error;
    }
    dev->isoch_streams[slot_idx] = stream;
    return 0;
}

static int usb_isoch_stream_submit(struct usb_isoch_stream *stream, u64 dma, unsigned int length,
                                   int sia, u16 frame_id)
{
    if (!stream || !stream->open || !stream->dev || !stream->dev->present)
        return -ENODEV;
    if (length > 0x1ffffu)
        return -EINVAL;
    struct device *dev = stream->dev;
    struct endpoint *ep = stream->ep;
    unsigned int max_pkt = stream->info.max_packet ? stream->info.max_packet : 1u;
    unsigned int packets = length ? (length + max_pkt - 1u) / max_pkt : 1u;
    unsigned int burst_pkts = (unsigned int)stream->info.max_burst + 1u;
    unsigned int bursts = (packets + burst_pkts - 1u) / burst_pkts;
    unsigned int tbc = bursts > 0 ? bursts - 1u : 0u;
    if (tbc > 3u)
        tbc = 3u;
    unsigned int last_pkts = packets - (bursts - 1u) * burst_pkts;
    unsigned int tlbpc = last_pkts > 0 ? last_pkts - 1u : 0u;
    if (tlbpc > 15u)
        tlbpc = 15u;

    unsigned long flags = spk_spin_lock_irqsave(&stream->lock);
    if (!stream->open || stream->inflight >= ISOCH_MAX_PENDING) {
        spk_spin_unlock_irqrestore(&stream->lock, flags);
        return -EBUSY;
    }
    u32 control = TRB_TYPE(TRB_ISOCH) | TRB_IOC | ((tbc & 0x3u) << 7) | ((tlbpc & 0xfu) << 16);
    if (stream->info.ep_addr & 0x80u)
        control |= TRB_ISP;
    if (sia || stream->needs_resync) {
        control |= TRB_SIA;
        stream->needs_resync = 0;
        stream->next_frame = (u16)((xhci_current_frame() + 2u) & 0x7ffu);
    } else {
        u16 fid = frame_id <= 0x7ffu ? frame_id : stream->next_frame;
        control |= ((u32)(fid & 0x7ffu) << 20);
        unsigned int iv = isoch_interval_exponent(dev->speed, stream->info.interval);
        unsigned int step = iv >= 3 ? (1u << (iv - 3)) : 1u;
        stream->next_frame = (u16)((fid + step) & 0x7ffu);
    }
    u64 trb_dma = ring_push(&ep->ring, (u32)dma, (u32)(dma >> 32), length & 0x1ffffu, control);
    struct usb_isoch_packet *pkt = &stream->pkts[stream->tail];
    pkt->trb_dma = trb_dma;
    pkt->req_len = length;
    pkt->actual_len = 0;
    pkt->cc = 0;
    pkt->done = 0;
    stream->tail = (stream->tail + 1u) % ISOCH_MAX_PENDING;
    stream->inflight++;
    doorbell(dev->slot, ep->dci);
    spk_spin_unlock_irqrestore(&stream->lock, flags);
    return 0;
}

static int usb_isoch_stream_poll(struct usb_isoch_stream *stream, unsigned int *actual_len,
                                 int *cc_out)
{
    if (!stream || !stream->open)
        return -ENODEV;
    unsigned long flags = spk_spin_lock_irqsave(&stream->lock);
    if (stream->inflight == 0 || !stream->pkts[stream->head].done) {
        spk_spin_unlock_irqrestore(&stream->lock, flags);
        return 0;
    }
    struct usb_isoch_packet pkt = stream->pkts[stream->head];
    stream->head = (stream->head + 1u) % ISOCH_MAX_PENDING;
    stream->inflight--;
    spk_spin_unlock_irqrestore(&stream->lock, flags);
    if (actual_len)
        *actual_len = pkt.actual_len;
    if (cc_out)
        *cc_out = pkt.cc;
    return 1;
}

static void usb_isoch_stream_close(struct usb_isoch_stream *stream)
{
    if (!stream || !stream->open)
        return;
    struct device *dev = stream->dev;
    struct endpoint *ep = stream->ep;
    unsigned long flags = spk_spin_lock_irqsave(&stream->lock);
    stream->open = 0;
    if (ep)
        ep->isoch_stream = 0;
    spk_spin_unlock_irqrestore(&stream->lock, flags);
    if (dev) {
        for (int i = 0; i < MAX_ISOCH_STREAMS; i++)
            if (dev->isoch_streams[i] == stream)
                dev->isoch_streams[i] = 0;
        if (ep && ep->active) {
            if (dev->present && !hc.shutting_down) {
                unsigned int max_dci = device_max_dci(dev, ep->dci);
                fill_slot_context(dev, max_dci);
                volatile u32 *ctrl = in_ctrl(dev);
                ctrl[0] = 1u << ep->dci;
                ctrl[1] = 1u;
                command((u32)dev->in_ctx_dma, (u32)(dev->in_ctx_dma >> 32),
                        TRB_TYPE(TRB_CONFIGURE_EP) | (dev->slot << 24), 0);
                control_transfer(dev, 0x01, 0x0b, 0, stream->info.interface, 0, 0);
            }
            endpoint_free(ep);
        }
    }
    stream->ep = 0;
    stream->dev = 0;
}

static const struct usb_isoch_ops usb_isoch_driver_ops = {
    .open = usb_isoch_stream_open,
    .submit = usb_isoch_stream_submit,
    .poll = usb_isoch_stream_poll,
    .close = usb_isoch_stream_close,
};

/* ---- HID boot protocol + generic HID 1.11 report descriptor parser ---- */
static const u8 hid_keymap[0x68] = {
    0,   0,   0,   0,   30,  48,  46,  32,  18,  33,  34,  35,  23,  36,  37,  38,
    50,  49,  24,  25,  16,  19,  31,  20,  22,  47,  17,  45,  21,  44,  2,   3,
    4,   5,   6,   7,   8,   9,   10,  11,  28,  1,   14,  15,  57,  12,  13,  26,
    27,  43,  43,  39,  40,  41,  51,  52,  53,  58,  59,  60,  61,  62,  63,  64,
    65,  66,  67,  68,  87,  88,  99,  70,  119, 110, 102, 104, 111, 107, 109, 106,
    105, 108, 103, 69,  98,  55,  74,  78,  96,  79,  80,  81,  75,  76,  77,  71,
    72,  73,  82,  83,  86,  127, 116, 117,
};
static const u8 modifier_keys[8] = {29, 42, 56, 125, 97, 54, 100, 126};
static const unsigned int mouse_buttons[8] = {
    BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA, BTN_FORWARD, BTN_BACK, BTN_TASK,
};

static unsigned int hid_usage_to_keycode(u32 usage)
{
    if (usage >= 4 && usage < sizeof(hid_keymap))
        return hid_keymap[usage];
    if (usage >= 0xe0u && usage <= 0xe7u)
        return modifier_keys[usage - 0xe0u];
    return 0;
}

static s32 hid_extract_bits(const u8 *data, unsigned int data_bytes, unsigned int bit_offset,
                            unsigned int bit_size, int is_signed)
{
    if (bit_size == 0 || bit_size > 32)
        return 0;
    if ((bit_offset + bit_size + 7u) / 8u > data_bytes)
        return 0;
    u32 val = 0;
    for (unsigned int i = 0; i < bit_size; i++) {
        unsigned int pos = bit_offset + i;
        u32 bit = (u32)((data[pos >> 3] >> (pos & 7u)) & 1u);
        val |= bit << i;
    }
    if (is_signed && bit_size < 32 && (val & (1u << (bit_size - 1u))))
        val |= ~((1u << bit_size) - 1u);
    return (s32)val;
}

#define HID_GLOBAL_STACK_MAX 8
#define HID_LOCAL_USAGE_MAX 64
#define HID_MAX_REPORT_IDS 16

struct hid_global {
    u32 usage_page;
    s32 logical_min;
    s32 logical_max;
    u32 logical_max_u;
    u32 report_size;
    u32 report_count;
    u8 report_id;
};

struct hid_local {
    u32 usages[HID_LOCAL_USAGE_MAX];
    unsigned int usage_count;
    u32 usage_min;
    u32 usage_max;
    int has_usage_min;
    int has_usage_max;
};

struct hid_report_cursor {
    u8 id;
    int used;
    u32 bit_offset;
    int has_abs_x;
    int has_abs_y;
    int has_tip;
};

static struct hid_report_cursor *hid_get_cursor(struct hid_report_cursor *cursors, u8 report_id)
{
    for (unsigned int i = 0; i < HID_MAX_REPORT_IDS; i++) {
        if (cursors[i].used && cursors[i].id == report_id)
            return &cursors[i];
    }
    for (unsigned int i = 0; i < HID_MAX_REPORT_IDS; i++) {
        if (!cursors[i].used) {
            cursors[i].used = 1;
            cursors[i].id = report_id;
            cursors[i].bit_offset = 0;
            cursors[i].has_abs_x = 0;
            cursors[i].has_abs_y = 0;
            cursors[i].has_tip = 0;
            return &cursors[i];
        }
    }
    return 0;
}

static int hid_add_field(struct hid *hid, const struct hid_field *f)
{
    if (hid->num_fields >= MAX_HID_FIELDS)
        return 0;
    if (!hid->fields) {
        hid->fields = spk_kzalloc(MAX_HID_FIELDS * sizeof(struct hid_field));
        if (!hid->fields)
            return -ENOMEM;
    }
    hid->fields[hid->num_fields++] = *f;
    return 0;
}

static int hid_parse_report_desc(struct hid *hid, const u8 *desc, unsigned int len)
{
    struct hid_global g;
    struct hid_global stack[HID_GLOBAL_STACK_MAX];
    unsigned int stack_top = 0;
    struct hid_local local;
    struct hid_report_cursor cursors[HID_MAX_REPORT_IDS];

    memset(&g, 0, sizeof(g));
    memset(&local, 0, sizeof(local));
    memset(cursors, 0, sizeof(cursors));

    unsigned int pos = 0;
    while (pos < len) {
        u8 prefix = desc[pos];
        if (prefix == 0xfeu) {
            /* Long item: skip bDataSize + 3 bytes. */
            if (pos + 3 > len)
                break;
            unsigned int dsize = desc[pos + 1];
            if (pos + 3 + dsize > len)
                break;
            pos += 3 + dsize;
            continue;
        }
        unsigned int bsize = prefix & 0x03u;
        unsigned int size = bsize == 3u ? 4u : bsize;
        unsigned int btype = (prefix >> 2) & 0x03u;
        unsigned int btag = (prefix >> 4) & 0x0fu;
        if (pos + 1 + size > len)
            break;
        u32 uval = 0;
        for (unsigned int i = 0; i < size; i++)
            uval |= (u32)desc[pos + 1 + i] << (i * 8u);
        s32 sval = 0;
        if (size == 1)
            sval = (s32)(signed char)uval;
        else if (size == 2)
            sval = (s32)(short)uval;
        else if (size == 4)
            sval = (s32)uval;
        pos += 1 + size;

        if (btype == 1) { /* Global item */
            switch (btag) {
            case 0x0:
                g.usage_page = uval;
                break;
            case 0x1:
                g.logical_min = sval;
                break;
            case 0x2:
                g.logical_max = sval;
                g.logical_max_u = uval;
                break;
            case 0x7:
                g.report_size = uval;
                break;
            case 0x8:
                g.report_id = (u8)(uval & 0xffu);
                if (g.report_id != 0)
                    hid->has_report_ids = 1;
                break;
            case 0x9:
                g.report_count = uval;
                break;
            case 0xa: /* PUSH */
                if (stack_top < HID_GLOBAL_STACK_MAX)
                    stack[stack_top++] = g;
                break;
            case 0xb: /* POP */
                if (stack_top > 0)
                    g = stack[--stack_top];
                break;
            default:
                break;
            }
        } else if (btype == 2) { /* Local item */
            u32 full = size == 4 ? uval : ((g.usage_page << 16) | (uval & 0xffffu));
            switch (btag) {
            case 0x0: /* Usage */
                if (local.usage_count < HID_LOCAL_USAGE_MAX)
                    local.usages[local.usage_count++] = full;
                break;
            case 0x1: /* Usage Minimum */
                local.usage_min = full;
                local.has_usage_min = 1;
                break;
            case 0x2: /* Usage Maximum */
                local.usage_max = full;
                local.has_usage_max = 1;
                break;
            default:
                break;
            }
        } else if (btype == 0) { /* Main item */
            if (btag == 0x8) { /* Input */
                struct hid_report_cursor *cur = hid_get_cursor(cursors, g.report_id);
                u32 total_bits = g.report_size * g.report_count;
                int is_const = (uval & 0x01u) != 0;
                int is_var = (uval & 0x02u) != 0;
                int is_rel = (uval & 0x04u) != 0;
                s32 lmin = g.logical_min;
                s32 lmax = g.logical_max;
                if (lmin >= 0 && lmax < 0)
                    lmax = (s32)(g.logical_max_u > 0x7fffffffu ? 0x7fffffffu : g.logical_max_u);
                int is_signed = lmin < 0;

                if (cur && !is_const && cur->bit_offset < 65536u && g.report_size > 0 &&
                    g.report_size <= 32 && g.report_count > 0 && g.report_count <= 256) {
                    u32 bit = cur->bit_offset;
                    if (!is_var && (g.usage_page == 0x07u ||
                                    (local.has_usage_min && (local.usage_min >> 16) == 0x07u))) {
                        /* Keyboard/Keypad keycode array */
                        struct hid_field f;
                        memset(&f, 0, sizeof(f));
                        f.kind = HF_KEY_ARRAY;
                        f.report_id = g.report_id;
                        f.bit_offset = (u16)bit;
                        f.bit_size = (u8)g.report_size;
                        f.count = (u16)g.report_count;
                        f.usage_page = 0x07u;
                        f.logical_min = lmin;
                        f.logical_max = lmax;
                        if (hid_add_field(hid, &f) < 0)
                            return -ENOMEM;
                        hid->has_keyboard = 1;
                        if (g.report_count > hid->max_key_array)
                            hid->max_key_array = g.report_count;
                    } else if (is_var && g.report_size == 1 && local.has_usage_min &&
                               local.has_usage_max && local.usage_max >= local.usage_min &&
                               (local.usage_min >> 16) == 0x09u) {
                        /* Contiguous Button bitmap */
                        struct hid_field f;
                        memset(&f, 0, sizeof(f));
                        f.kind = HF_BUTTONS;
                        f.report_id = g.report_id;
                        f.bit_offset = (u16)bit;
                        f.bit_size = 1;
                        f.count = (u16)g.report_count;
                        f.usage_page = 0x09u;
                        f.usage_base = local.usage_min & 0xffffu;
                        f.logical_min = lmin;
                        f.logical_max = lmax;
                        if (hid_add_field(hid, &f) < 0)
                            return -ENOMEM;
                        hid->has_mouse = 1;
                        unsigned int end_btn = (unsigned int)(f.usage_base + f.count - 1u);
                        if (end_btn > hid->max_buttons)
                            hid->max_buttons = end_btn;
                    } else if (is_var && g.report_size == 1 && local.has_usage_min &&
                               local.has_usage_max && local.usage_max >= local.usage_min &&
                               (local.usage_min >> 16) == 0x07u) {
                        /* Contiguous Keyboard bitmap (modifiers 0xE0..0xE7 or NKRO bitmap) */
                        struct hid_field f;
                        memset(&f, 0, sizeof(f));
                        f.kind = HF_KEY_BITMAP;
                        f.report_id = g.report_id;
                        f.bit_offset = (u16)bit;
                        f.bit_size = 1;
                        f.count = (u16)g.report_count;
                        f.usage_page = 0x07u;
                        f.usage_base = local.usage_min & 0xffffu;
                        f.logical_min = lmin;
                        f.logical_max = lmax;
                        if (hid_add_field(hid, &f) < 0)
                            return -ENOMEM;
                        hid->has_keyboard = 1;
                        if (f.usage_base < 0xe0u || f.count > 8u)
                            hid->has_nkro = 1;
                    } else if (is_var) {
                        for (unsigned int i = 0; i < g.report_count; i++) {
                            u32 full = 0;
                            if (local.has_usage_min && local.has_usage_max &&
                                local.usage_max >= local.usage_min) {
                                full = local.usage_min + i;
                                if (full > local.usage_max)
                                    full = local.usage_max;
                            } else if (local.usage_count > 0) {
                                full = local.usages[i < local.usage_count ? i
                                                                          : local.usage_count - 1];
                            } else {
                                break;
                            }
                            u16 page = (u16)(full >> 16);
                            u16 uid = (u16)(full & 0xffffu);
                            struct hid_field f;
                            memset(&f, 0, sizeof(f));
                            f.report_id = g.report_id;
                            f.bit_offset = (u16)(bit + i * g.report_size);
                            f.bit_size = (u8)g.report_size;
                            f.count = 1;
                            f.is_signed = (u8)is_signed;
                            f.is_relative = (u8)is_rel;
                            f.usage_page = page;
                            f.usage_base = uid;
                            f.logical_min = lmin;
                            f.logical_max = lmax;

                            if (page == 0x09u && uid >= 1 && uid <= 8) {
                                f.kind = HF_BUTTONS;
                                hid->has_mouse = 1;
                                if (uid > hid->max_buttons)
                                    hid->max_buttons = uid;
                            } else if (page == 0x01u && uid == 0x30u) {
                                if (is_rel) {
                                    f.kind = HF_REL_AXIS;
                                    f.ev_code = REL_X;
                                    hid->has_mouse = 1;
                                } else if (!cur->has_abs_x) {
                                    f.kind = HF_ABS_AXIS;
                                    f.ev_code = ABS_X;
                                    cur->has_abs_x = 1;
                                    hid->has_abs = 1;
                                }
                            } else if (page == 0x01u && uid == 0x31u) {
                                if (is_rel) {
                                    f.kind = HF_REL_AXIS;
                                    f.ev_code = REL_Y;
                                    hid->has_mouse = 1;
                                } else if (!cur->has_abs_y) {
                                    f.kind = HF_ABS_AXIS;
                                    f.ev_code = ABS_Y;
                                    cur->has_abs_y = 1;
                                    hid->has_abs = 1;
                                }
                            } else if (page == 0x01u && uid == 0x32u) {
                                f.kind = is_rel ? HF_REL_AXIS : HF_ABS_AXIS;
                                f.ev_code = is_rel ? REL_Z : ABS_Z;
                            } else if (page == 0x01u && uid == 0x38u) {
                                f.kind = HF_REL_AXIS;
                                f.ev_code = REL_WHEEL;
                                hid->has_mouse = 1;
                            } else if (page == 0x0cu && uid == 0x0238u) {
                                f.kind = HF_REL_AXIS;
                                f.ev_code = REL_HWHEEL;
                                hid->has_mouse = 1;
                                hid->has_hwheel = 1;
                            } else if (page == 0x0du && uid == 0x42u && !cur->has_tip) {
                                f.kind = HF_DIG_TIP;
                                f.ev_code = BTN_TOUCH;
                                cur->has_tip = 1;
                                hid->has_touchpad = 1;
                            } else if (page == 0x0du && uid == 0x54u) {
                                f.kind = HF_DIG_CONTACT;
                                hid->has_touchpad = 1;
                                hid->has_contact_count = 1;
                            } else if (page == 0x0du && uid == 0x30u) {
                                f.kind = HF_ABS_AXIS;
                                f.ev_code = ABS_PRESSURE;
                                hid->has_touchpad = 1;
                                hid->has_abs = 1;
                            } else if (page == 0x07u && hid_usage_to_keycode(uid)) {
                                f.kind = HF_KEY_BITMAP;
                                hid->has_keyboard = 1;
                                if (uid < 0xe0u)
                                    hid->has_nkro = 1;
                            }

                            if (f.kind != HF_NONE) {
                                if (hid_add_field(hid, &f) < 0)
                                    return -ENOMEM;
                            }
                        }
                    }
                }
                if (cur)
                    cur->bit_offset += total_bits;
            }
            /* Every Main item clears Local state (HID 1.11 6.2.2.8). */
            memset(&local, 0, sizeof(local));
        }
    }
    return 0;
}

static int key_in(const u8 *report, u8 usage)
{
    for (int i = 2; i < 8; i++)
        if (report[i] == usage)
            return 1;
    return 0;
}

static void hid_report_generic(struct hid *hid, const u8 *report, unsigned int length)
{
    u8 rid = 0;
    const u8 *payload = report;
    unsigned int payload_len = length;
    if (hid->has_report_ids) {
        if (length < 2)
            return;
        rid = report[0];
        payload = report + 1;
        payload_len = length - 1;
    }
    int matched = 0;
    int has_key_fields = 0;
    int key_rollover = 0;
    u8 next_keys[32];
    memset(next_keys, 0, sizeof(next_keys));
    u16 next_buttons = hid->prev_buttons;
    int has_btn_fields = 0;

    for (unsigned int i = 0; i < hid->num_fields; i++) {
        const struct hid_field *f = &hid->fields[i];
        if (hid->has_report_ids && f->report_id != rid)
            continue;
        matched = 1;
        switch (f->kind) {
        case HF_BUTTONS: {
            has_btn_fields = 1;
            for (unsigned int b = 0; b < f->count; b++) {
                u32 btn_num = f->usage_base + b;
                if (btn_num < 1 || btn_num > 8)
                    continue;
                s32 v = hid_extract_bits(payload, payload_len,
                                         (unsigned int)f->bit_offset + b * f->bit_size,
                                         f->bit_size, 0);
                if (v)
                    next_buttons |= (u16)(1u << (btn_num - 1u));
                else
                    next_buttons &= (u16)~(1u << (btn_num - 1u));
            }
            break;
        }
        case HF_REL_AXIS: {
            s32 v = hid_extract_bits(payload, payload_len, f->bit_offset, f->bit_size,
                                     f->is_signed);
            if (v != 0)
                spk_input_event(hid->input, SPK_EV_REL, f->ev_code, v);
            break;
        }
        case HF_ABS_AXIS: {
            s32 v = hid_extract_bits(payload, payload_len, f->bit_offset, f->bit_size,
                                     f->is_signed);
            spk_input_event(hid->input, SPK_EV_ABS, f->ev_code, v);
            break;
        }
        case HF_KEY_BITMAP: {
            has_key_fields = 1;
            for (unsigned int k = 0; k < f->count; k++) {
                u32 usage = f->usage_base + k;
                if (usage >= 256)
                    continue;
                s32 v = hid_extract_bits(payload, payload_len,
                                         (unsigned int)f->bit_offset + k * f->bit_size,
                                         f->bit_size, 0);
                if (v)
                    next_keys[usage >> 3] |= (u8)(1u << (usage & 7u));
            }
            break;
        }
        case HF_KEY_ARRAY: {
            has_key_fields = 1;
            for (unsigned int k = 0; k < f->count; k++) {
                s32 usage = hid_extract_bits(payload, payload_len,
                                             (unsigned int)f->bit_offset + k * f->bit_size,
                                             f->bit_size, 0);
                if (usage == 1) { /* ErrorRollOver */
                    key_rollover = 1;
                    break;
                }
                if (usage > 3 && usage < 256)
                    next_keys[(unsigned int)usage >> 3] |= (u8)(1u << ((unsigned int)usage & 7u));
            }
            break;
        }
        case HF_DIG_TIP: {
            u8 tip = hid_extract_bits(payload, payload_len, f->bit_offset, f->bit_size, 0) ? 1 : 0;
            if (tip != hid->prev_tip) {
                spk_input_event(hid->input, SPK_EV_KEY, BTN_TOUCH, tip);
                if (!hid->has_contact_count)
                    spk_input_event(hid->input, SPK_EV_KEY, BTN_TOOL_FINGER, tip);
                hid->prev_tip = tip;
            }
            break;
        }
        case HF_DIG_CONTACT: {
            s32 cnt = hid_extract_bits(payload, payload_len, f->bit_offset, f->bit_size, 0);
            if (cnt < 0)
                cnt = 0;
            if (cnt > 5)
                cnt = 5;
            u8 c = (u8)cnt;
            if (c != hid->prev_contacts) {
                static const unsigned int tap_codes[5] = {
                    BTN_TOOL_FINGER, BTN_TOOL_DOUBLETAP, BTN_TOOL_TRIPLETAP, BTN_TOOL_QUADTAP,
                    BTN_TOOL_QUINTTAP,
                };
                if (hid->prev_contacts >= 1 && hid->prev_contacts <= 5)
                    spk_input_event(hid->input, SPK_EV_KEY, tap_codes[hid->prev_contacts - 1], 0);
                if (c >= 1 && c <= 5)
                    spk_input_event(hid->input, SPK_EV_KEY, tap_codes[c - 1], 1);
                hid->prev_contacts = c;
            }
            break;
        }
        default:
            break;
        }
    }

    if (!matched)
        return;

    if (has_btn_fields) {
        u16 changed = next_buttons ^ hid->prev_buttons;
        for (unsigned int bit = 0; bit < 8; bit++) {
            if (changed & (1u << bit))
                spk_input_event(hid->input, SPK_EV_KEY, mouse_buttons[bit],
                                (next_buttons >> bit) & 1u);
        }
        hid->prev_buttons = next_buttons;
    }

    if (has_key_fields && !key_rollover) {
        for (unsigned int byte = 0; byte < 32; byte++) {
            u8 diff = next_keys[byte] ^ hid->prev_keys[byte];
            if (!diff)
                continue;
            for (unsigned int bit = 0; bit < 8; bit++) {
                if (!(diff & (1u << bit)))
                    continue;
                u32 usage = byte * 8u + bit;
                unsigned int code = hid_usage_to_keycode(usage);
                if (code)
                    spk_input_event(hid->input, SPK_EV_KEY, code, (next_keys[byte] >> bit) & 1u);
            }
        }
        memcpy(hid->prev_keys, next_keys, 32);
    }

    spk_input_sync(hid->input);
}

static void hid_report(struct device *dev, struct hid *hid, unsigned int length)
{
    (void)dev;
    const u8 *report = hid->buffer;
    if (!hid->input)
        return;
    if (hid->kind == HID_REPORT) {
        hid_report_generic(hid, report, length);
        return;
    }
    if (hid->kind == HID_KEYBOARD) {
        if (length < 8 || report[2] == 1) /* ErrorRollOver */
            return;
        u8 changed = report[0] ^ hid->previous[0];
        for (int bit = 0; bit < 8; bit++)
            if (changed & (1u << bit))
                spk_input_event(hid->input, SPK_EV_KEY, modifier_keys[bit],
                                (report[0] >> bit) & 1);
        for (int i = 2; i < 8; i++) {
            u8 usage = hid->previous[i];
            if (usage > 3 && usage < sizeof(hid_keymap) && hid_keymap[usage] &&
                !key_in(report, usage))
                spk_input_event(hid->input, SPK_EV_KEY, hid_keymap[usage], 0);
        }
        for (int i = 2; i < 8; i++) {
            u8 usage = report[i];
            if (usage > 3 && usage < sizeof(hid_keymap) && hid_keymap[usage] &&
                !key_in(hid->previous, usage))
                spk_input_event(hid->input, SPK_EV_KEY, hid_keymap[usage], 1);
        }
        memcpy(hid->previous, report, 8);
    } else {
        if (length < 3)
            return;
        u8 changed = report[0] ^ hid->previous[0];
        for (int bit = 0; bit < 3; bit++)
            if (changed & (1u << bit))
                spk_input_event(hid->input, SPK_EV_KEY, mouse_buttons[bit],
                                (report[0] >> bit) & 1);
        if (report[1])
            spk_input_event(hid->input, SPK_EV_REL, REL_X, (signed char)report[1]);
        if (report[2])
            spk_input_event(hid->input, SPK_EV_REL, REL_Y, (signed char)report[2]);
        if (length >= 4 && report[3])
            spk_input_event(hid->input, SPK_EV_REL, REL_WHEEL, (signed char)report[3]);
        hid->previous[0] = report[0];
    }
    spk_input_sync(hid->input);
}

static void hid_rearm(struct device *dev, struct hid *hid)
{
    struct endpoint *ep = hid->ep;
    ring_push(&ep->ring, (u32)hid->buffer_dma, (u32)(hid->buffer_dma >> 32), ep->max_packet,
              TRB_TYPE(TRB_NORMAL) | TRB_IOC | TRB_ISP);
    doorbell(dev->slot, ep->dci);
}

static int hid_start(struct device *dev, int index, unsigned int interface)
{
    struct hid *hid = &dev->hid[index];
    int is_boot_dev = hid->subclass == 1 && (hid->protocol == 1 || hid->protocol == 2);
    int parsed_ok = 0;

    if (hid->desc_len > 0) {
        u16 rlen = hid->desc_len > 4096 ? 4096 : hid->desc_len;
        u8 *rdesc = spk_kmalloc(rlen);
        if (rdesc) {
            /* HID 1.11 GET_DESCRIPTOR(Report = 0x22) on interface */
            if (control_transfer(dev, 0x81, 0x06, 0x2200, (u16)interface, rlen, rdesc) == 0) {
                if (hid_parse_report_desc(hid, rdesc, rlen) == 0 && hid->num_fields > 0)
                    parsed_ok = 1;
            }
            spk_kfree(rdesc);
        }
    }

    int use_report_proto = 0;
    if (!is_boot_dev) {
        if (!parsed_ok)
            return 0; /* vendor-specific or non-input HID interface */
        use_report_proto = 1;
    } else if (parsed_ok) {
        /* Keep fast boot protocol for standard 6KRO boot keyboards and 3-button
         * boot mice; upgrade to Report Protocol when the descriptor exposes
         * extra buttons, horizontal scroll, absolute axes, NKRO, or Report IDs. */
        int rich_mouse = hid->protocol == 2 &&
                         (hid->has_report_ids || hid->max_buttons > 3 || hid->has_hwheel ||
                          hid->has_abs || hid->has_touchpad);
        int rich_kbd = hid->protocol == 1 &&
                       (hid->has_report_ids || hid->has_nkro || hid->max_key_array > 6 ||
                        hid->has_mouse);
        if (rich_mouse || rich_kbd)
            use_report_proto = 1;
    }

    if (use_report_proto) {
        hid->kind = HID_REPORT;
        if (is_boot_dev)
            control_transfer(dev, 0x21, 0x0b, 1, (u16)interface, 0, 0); /* SET_PROTOCOL(report) */
    } else {
        hid->kind = hid->protocol == 1 ? HID_KEYBOARD : HID_MOUSE;
        if (control_transfer(dev, 0x21, 0x0b, 0, (u16)interface, 0, 0))
            spk_pr_warn("usb: SET_PROTOCOL(boot) failed");
    }
    control_transfer(dev, 0x21, 0x0a, 0, (u16)interface, 0, 0); /* SET_IDLE(0) */

    hid->buffer_len = hid->ep->max_packet < 64 ? 64 : hid->ep->max_packet;
    if (hid->buffer_len > 1024)
        hid->buffer_len = 1024;
    hid->buffer = dma_alloc(hid->buffer_len, 64, &hid->buffer_dma);
    if (!hid->buffer)
        return -ENOMEM;

    const char *label = "generic";
    const char *name = "USB HID Device";
    if (hid->kind == HID_KEYBOARD) {
        label = "keyboard";
        name = "USB Boot Keyboard";
    } else if (hid->kind == HID_MOUSE) {
        label = "mouse";
        name = "USB Boot Mouse";
    } else if (hid->has_keyboard) {
        label = "keyboard";
        name = "USB HID Keyboard";
    } else if (hid->has_touchpad) {
        label = "touchpad";
        name = "USB HID Touchpad";
    } else if (hid->has_mouse || hid->has_abs) {
        label = "mouse";
        name = hid->has_abs ? "USB HID Tablet" : "USB HID Mouse";
    }

    hid->input = spk_input_alloc(name, dev->phys, SPK_BUS_USB, dev->vendor, dev->product);
    if (!hid->input)
        return -ENOMEM;

    if (hid->kind == HID_KEYBOARD) {
        for (unsigned int i = 4; i < sizeof(hid_keymap); i++)
            if (hid_keymap[i])
                spk_input_set_capability(hid->input, SPK_EV_KEY, hid_keymap[i]);
        for (int i = 0; i < 8; i++)
            spk_input_set_capability(hid->input, SPK_EV_KEY, modifier_keys[i]);
    } else if (hid->kind == HID_MOUSE) {
        spk_input_set_capability(hid->input, SPK_EV_KEY, BTN_LEFT);
        spk_input_set_capability(hid->input, SPK_EV_KEY, BTN_RIGHT);
        spk_input_set_capability(hid->input, SPK_EV_KEY, BTN_MIDDLE);
        spk_input_set_capability(hid->input, SPK_EV_REL, REL_X);
        spk_input_set_capability(hid->input, SPK_EV_REL, REL_Y);
        spk_input_set_capability(hid->input, SPK_EV_REL, REL_WHEEL);
    } else {
        for (unsigned int i = 0; i < hid->num_fields; i++) {
            const struct hid_field *f = &hid->fields[i];
            switch (f->kind) {
            case HF_BUTTONS:
                for (unsigned int b = 0; b < f->count; b++) {
                    u32 bn = f->usage_base + b;
                    if (bn >= 1 && bn <= 8)
                        spk_input_set_capability(hid->input, SPK_EV_KEY, mouse_buttons[bn - 1]);
                }
                break;
            case HF_REL_AXIS:
                spk_input_set_capability(hid->input, SPK_EV_REL, f->ev_code);
                break;
            case HF_ABS_AXIS: {
                s32 lmin = f->logical_min;
                s32 lmax = f->logical_max > lmin ? f->logical_max : lmin + 1;
                spk_input_set_abs(hid->input, f->ev_code, lmin, lmax);
                break;
            }
            case HF_KEY_BITMAP:
                for (unsigned int k = 0; k < f->count; k++) {
                    unsigned int code = hid_usage_to_keycode(f->usage_base + k);
                    if (code)
                        spk_input_set_capability(hid->input, SPK_EV_KEY, code);
                }
                break;
            case HF_KEY_ARRAY:
                for (unsigned int k = 4; k < sizeof(hid_keymap); k++)
                    if (hid_keymap[k])
                        spk_input_set_capability(hid->input, SPK_EV_KEY, hid_keymap[k]);
                break;
            case HF_DIG_TIP:
                spk_input_set_capability(hid->input, SPK_EV_KEY, BTN_TOUCH);
                spk_input_set_capability(hid->input, SPK_EV_KEY, BTN_TOOL_FINGER);
                break;
            case HF_DIG_CONTACT:
                spk_input_set_capability(hid->input, SPK_EV_KEY, BTN_TOOL_FINGER);
                spk_input_set_capability(hid->input, SPK_EV_KEY, BTN_TOOL_DOUBLETAP);
                spk_input_set_capability(hid->input, SPK_EV_KEY, BTN_TOOL_TRIPLETAP);
                spk_input_set_capability(hid->input, SPK_EV_KEY, BTN_TOOL_QUADTAP);
                spk_input_set_capability(hid->input, SPK_EV_KEY, BTN_TOOL_QUINTTAP);
                break;
            default:
                break;
            }
        }
    }

    int error = spk_input_register(hid->input);
    if (error) {
        spk_input_free(hid->input);
        hid->input = 0;
        return error;
    }
    hid_rearm(dev, hid);
    spk_printk("USB_HID_OK %s port %u %04x:%04x (%s, %u fields)\n", label, dev->port, dev->vendor,
               dev->product, hid->kind == HID_REPORT ? "report" : "boot", hid->num_fields);
    return 0;
}

/* ---- mass storage (Bulk-Only Transport + Multi-LUN SCSI) -------------- */
static void msc_reset_recovery(struct device *dev)
{
    struct msc *msc = &dev->msc;
    /* Bulk-Only Mass Storage Reset + clear halt on both bulk pipes. */
    control_transfer(dev, 0x21, 0xff, 0, (u16)msc->interface, 0, 0);
    ep_clear_halt(dev, msc->in);
    ep_clear_halt(dev, msc->out);
}

static int msc_command(struct device *dev, u8 lun, const u8 *cdb, unsigned int cdb_length, int in,
                       u64 data_dma, unsigned int length, unsigned int *actual, u8 *csw_status)
{
    struct msc *msc = &dev->msc;
    /* CBW and CSW live at the end of the bounce buffer, after the data. */
    u8 *cbw = msc->buffer + BOUNCE_SIZE - 64;
    u64 cbw_dma = msc->buffer_dma + BOUNCE_SIZE - 64;
    u8 *csw = msc->buffer + BOUNCE_SIZE - 32;
    u64 csw_dma = msc->buffer_dma + BOUNCE_SIZE - 32;
    if (csw_status)
        *csw_status = 0xff;
    u32 tag = ++msc->tag;
    memset(cbw, 0, 31);
    cbw[0] = 'U', cbw[1] = 'S', cbw[2] = 'B', cbw[3] = 'C';
    memcpy(cbw + 4, &tag, 4);
    memcpy(cbw + 8, &length, 4);
    cbw[12] = in ? 0x80 : 0x00;
    cbw[13] = lun & 0x0fu;
    cbw[14] = (u8)cdb_length;
    memcpy(cbw + 15, cdb, cdb_length);
    int error = bulk_transfer(dev, msc->out, cbw_dma, 31, 0);
    if (error) {
        if (msc->out->xfer.cc == CC_STALL)
            ep_clear_halt(dev, msc->out);
        return error;
    }
    unsigned int moved = 0;
    if (length) {
        struct endpoint *data_ep = in ? msc->in : msc->out;
        error = bulk_transfer(dev, data_ep, data_dma, length, &moved);
        if (error) {
            if (data_ep->xfer.cc == CC_STALL) {
                /* Per BBB 6.7.2/6.7.3: clear stall then still read CSW. */
                ep_clear_halt(dev, data_ep);
            } else {
                return error;
            }
        }
    }
    error = bulk_transfer(dev, msc->in, csw_dma, 13, 0);
    if (error && msc->in->xfer.cc == CC_STALL) {
        ep_clear_halt(dev, msc->in);
        error = bulk_transfer(dev, msc->in, csw_dma, 13, 0);
    }
    if (error)
        return error;
    u32 signature, csw_tag;
    memcpy(&signature, csw, 4);
    memcpy(&csw_tag, csw + 4, 4);
    if (signature != 0x53425355u || csw_tag != tag) {
        msc_reset_recovery(dev);
        return -EIO;
    }
    if (csw_status)
        *csw_status = csw[12];
    if (csw[12] == 2) { /* Phase Error */
        msc_reset_recovery(dev);
        return -EIO;
    }
    if (csw[12] != 0)
        return -EIO;
    if (actual)
        *actual = moved;
    return 0;
}

static int msc_request_sense(struct device *dev, u8 lun, u8 *sense_key, u8 *asc)
{
    struct msc *msc = &dev->msc;
    u8 cdb[6] = {0x03, 0, 0, 0, 18, 0};
    unsigned int moved = 0;
    int err = msc_command(dev, lun, cdb, 6, 1, msc->buffer_dma, 18, &moved, 0);
    if (err || moved < 13)
        return -EIO;
    if (sense_key)
        *sense_key = msc->buffer[2] & 0x0fu;
    if (asc)
        *asc = msc->buffer[12];
    return 0;
}

static int msc_rw(struct msc_lun *ml, int write, u64 lba, unsigned int count, u8 *buffer)
{
    struct device *dev = ml->dev;
    struct msc *msc = &dev->msc;
    unsigned int per_chunk = (BOUNCE_SIZE - 64) / ml->block_size;
    int error = 0;
    spk_mutex_lock(msc->lock);
    while (count && !error) {
        unsigned int blocks = count < per_chunk ? count : per_chunk;
        unsigned int bytes = blocks * ml->block_size;
        u8 cdb[10] = {write ? 0x2a : 0x28, 0, (u8)(lba >> 24), (u8)(lba >> 16), (u8)(lba >> 8),
                      (u8)lba, 0, (u8)(blocks >> 8), (u8)blocks, 0};
        if (lba + blocks > 0xffffffffull) {
            error = -EINVAL;
            break;
        }
        if (write)
            memcpy(msc->buffer, buffer, bytes);
        unsigned int moved = 0;
        u8 status = 0;
        error = msc_command(dev, ml->lun, cdb, 10, !write, msc->buffer_dma, bytes, &moved, &status);
        if (error && status == 1) {
            /* Retry once after REQUEST_SENSE (e.g. Unit Attention). */
            msc_request_sense(dev, ml->lun, 0, 0);
            if (write)
                memcpy(msc->buffer, buffer, bytes);
            moved = 0;
            error = msc_command(dev, ml->lun, cdb, 10, !write, msc->buffer_dma, bytes, &moved, 0);
        }
        if (!error && moved != bytes)
            error = -EIO;
        if (!error && !write)
            memcpy(buffer, msc->buffer, bytes);
        buffer += bytes;
        lba += blocks;
        count -= blocks;
    }
    spk_mutex_unlock(msc->lock);
    return error;
}

static int msc_read(void *priv, unsigned long long lba, unsigned int count, void *buffer)
{
    struct msc_lun *ml = priv;
    if (!ml->dev->present)
        return -ENODEV;
    return msc_rw(ml, 0, lba, count, buffer);
}

static int msc_write(void *priv, unsigned long long lba, unsigned int count, const void *buffer)
{
    struct msc_lun *ml = priv;
    if (!ml->dev->present)
        return -ENODEV;
    return msc_rw(ml, 1, lba, count, (u8 *)buffer);
}

static int msc_flush(void *priv)
{
    struct msc_lun *ml = priv;
    if (!ml->dev->present)
        return -ENODEV;
    u8 cdb[10] = {0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0};
    spk_mutex_lock(ml->dev->msc.lock);
    int error = msc_command(ml->dev, ml->lun, cdb, 10, 0, 0, 0, 0, 0);
    spk_mutex_unlock(ml->dev->msc.lock);
    return error;
}

static const struct spk_blkdev_ops msc_ops = {
    .read = msc_read,
    .write = msc_write,
    .flush = msc_flush,
};

static void trim_ascii(char *out, const u8 *in, unsigned int length)
{
    unsigned int n = 0;
    for (unsigned int i = 0; i < length; i++)
        out[n++] = (in[i] >= 32 && in[i] < 127) ? (char)in[i] : ' ';
    while (n && out[n - 1] == ' ')
        n--;
    out[n] = 0;
}

static int msc_probe_lun(struct device *dev, u8 lun)
{
    struct msc *msc = &dev->msc;
    struct msc_lun *ml = &msc->luns[lun];
    u8 *data = msc->buffer;
    u8 inquiry[6] = {0x12, 0, 0, 0, 36, 0};
    u8 status = 0;

    spk_mutex_lock(msc->lock);
    if (msc_command(dev, lun, inquiry, 6, 1, msc->buffer_dma, 36, 0, &status)) {
        if (status == 1)
            msc_request_sense(dev, lun, 0, 0);
        if (msc_command(dev, lun, inquiry, 6, 1, msc->buffer_dma, 36, 0, 0)) {
            spk_mutex_unlock(msc->lock);
            return -EIO;
        }
    }
    u8 pqual = (data[0] >> 5) & 0x07u;
    u8 ptype = data[0] & 0x1fu;
    if (pqual == 3 || (ptype != 0x00u && ptype != 0x0eu)) {
        spk_mutex_unlock(msc->lock);
        return -ENODEV; /* not a connected direct-access LUN */
    }

    char model[32];
    {
        char vendor[9], product[17];
        trim_ascii(vendor, data + 8, 8);
        trim_ascii(product, data + 16, 16);
        unsigned int n = 0;
        for (const char *p = vendor; *p && n < 30; p++)
            model[n++] = *p;
        if (n < 30)
            model[n++] = ' ';
        for (const char *p = product; *p && n < 31; p++)
            model[n++] = *p;
        model[n] = 0;
    }
    spk_mutex_unlock(msc->lock);

    u8 ready[6] = {0, 0, 0, 0, 0, 0};
    int error = -EIO;
    for (int attempt = 0; attempt < 5 && error; attempt++) {
        status = 0;
        spk_mutex_lock(msc->lock);
        error = msc_command(dev, lun, ready, 6, 0, 0, 0, 0, &status);
        if (error && status == 1) {
            u8 sk = 0, asc = 0;
            if (msc_request_sense(dev, lun, &sk, &asc) == 0 && sk == 0x02u && asc == 0x3au) {
                spk_mutex_unlock(msc->lock);
                return -ENODEV; /* medium not present */
            }
        }
        spk_mutex_unlock(msc->lock);
        if (error)
            spk_msleep(100); /* media spin-up; Linux retries the same way */
    }
    if (error)
        return error;

    u8 capacity[10] = {0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0};
    status = 0;
    spk_mutex_lock(msc->lock);
    if (msc_command(dev, lun, capacity, 10, 1, msc->buffer_dma, 8, 0, &status)) {
        if (status == 1)
            msc_request_sense(dev, lun, 0, 0);
        if (msc_command(dev, lun, capacity, 10, 1, msc->buffer_dma, 8, 0, 0)) {
            spk_mutex_unlock(msc->lock);
            return -EIO;
        }
    }
    u32 last = (u32)data[0] << 24 | (u32)data[1] << 16 | (u32)data[2] << 8 | data[3];
    u32 block_size = (u32)data[4] << 24 | (u32)data[5] << 16 | (u32)data[6] << 8 | data[7];
    spk_mutex_unlock(msc->lock);
    u64 blocks = (u64)last + 1u;
    if (blocks == 0 || block_size == 0 || block_size > 4096 || (block_size & (block_size - 1)))
        return -EIO;

    ml->dev = dev;
    ml->lun = lun;
    ml->block_size = block_size;
    ml->blocks = blocks;

    char serial[16];
    unsigned int n = 0;
    const char hex[] = "0123456789abcdef";
    serial[n++] = 'u', serial[n++] = 's', serial[n++] = 'b';
    serial[n++] = hex[(dev->slot >> 4) & 15], serial[n++] = hex[dev->slot & 15];
    if (lun > 0) {
        serial[n++] = 'l';
        serial[n++] = (char)('0' + lun);
    }
    serial[n] = 0;

    ml->blkdev = spk_blkdev_register("sd", model, serial, ml->block_size, ml->blocks, 1, 0,
                                     &msc_ops, ml);
    if (!ml->blkdev)
        return -ENOMEM;
    ml->active = 1;
    char name[16];
    spk_blkdev_name(ml->blkdev, name, sizeof(name));
    spk_printk("USB_MSC_OK %s lun %u '%s' %u blocks of %u bytes\n", name, (unsigned int)lun, model,
               (u32)ml->blocks, ml->block_size);
    return 0;
}

static int msc_start(struct device *dev)
{
    struct msc *msc = &dev->msc;
    msc->lock = spk_mutex_alloc();
    msc->buffer = dma_alloc(BOUNCE_SIZE, 4096, &msc->buffer_dma);
    if (!msc->lock || !msc->buffer)
        return -ENOMEM;

    /* BBB GET_MAX_LUN (0xA1, 0xFE); single-LUN devices may STALL
     * (control_transfer clears EP0 halt on CC_STALL automatically). */
    u8 raw_max_lun = 0;
    if (control_transfer(dev, 0xa1, 0xfe, 0, (u16)msc->interface, 1, &raw_max_lun))
        raw_max_lun = 0;
    if (raw_max_lun > MAX_MSC_LUNS - 1)
        raw_max_lun = MAX_MSC_LUNS - 1;
    msc->max_lun = raw_max_lun;

    int found = 0;
    for (unsigned int lun = 0; lun <= msc->max_lun; lun++) {
        if (msc_probe_lun(dev, (u8)lun) == 0)
            found++;
    }
    return found > 0 ? 0 : -EIO;
}

/* ---- USB Hub class driver (Class 0x09) -------------------------------- */
static struct device *attach_device(struct device *parent_hub, unsigned int port,
                                    unsigned int root_port, unsigned int route, unsigned int depth,
                                    unsigned int speed, unsigned int tt_slot, unsigned int tt_port,
                                    unsigned int tt_mtt);
static void device_release(struct device *dev);

static int hub_get_port_status(struct device *hub_dev, unsigned int port, u16 *status, u16 *change)
{
    u8 buf[4];
    int err = control_transfer(hub_dev, 0xa3, 0x00, 0, (u16)port, 4, buf);
    if (err)
        return err;
    *status = (u16)(buf[0] | ((u16)buf[1] << 8));
    *change = (u16)(buf[2] | ((u16)buf[3] << 8));
    return 0;
}

static int hub_set_port_feature(struct device *hub_dev, unsigned int port, u16 feature)
{
    return control_transfer(hub_dev, 0x23, 0x03, feature, (u16)port, 0, 0);
}

static int hub_clear_port_feature(struct device *hub_dev, unsigned int port, u16 feature)
{
    return control_transfer(hub_dev, 0x23, 0x01, feature, (u16)port, 0, 0);
}

static void hub_clear_port_changes(struct device *hub_dev, unsigned int port, u16 change)
{
    if (change & HUB_PORT_CHG_CONNECTION)
        hub_clear_port_feature(hub_dev, port, HUB_FEAT_C_PORT_CONNECTION);
    if (change & HUB_PORT_CHG_ENABLE)
        hub_clear_port_feature(hub_dev, port, HUB_FEAT_C_PORT_ENABLE);
    if (change & HUB_PORT_CHG_SUSPEND)
        hub_clear_port_feature(hub_dev, port, HUB_FEAT_C_PORT_SUSPEND);
    if (change & HUB_PORT_CHG_OVER_CURRENT)
        hub_clear_port_feature(hub_dev, port, HUB_FEAT_C_PORT_OVER_CURRENT);
    if (change & HUB_PORT_CHG_RESET)
        hub_clear_port_feature(hub_dev, port, HUB_FEAT_C_PORT_RESET);
    if (hub_dev->speed >= USB_SPEED_SUPER) {
        if (change & HUB_PORT_CHG_BH_RESET)
            hub_clear_port_feature(hub_dev, port, HUB_FEAT_C_BH_PORT_RESET);
        if (change & HUB_PORT_CHG_LINK_STATE)
            hub_clear_port_feature(hub_dev, port, HUB_FEAT_C_PORT_LINK_STATE);
        if (change & HUB_PORT_CHG_CONFIG_ERR)
            hub_clear_port_feature(hub_dev, port, HUB_FEAT_C_PORT_CONFIG_ERROR);
    }
}

static int hub_read_descriptor(struct device *dev)
{
    u8 desc[12];
    memset(desc, 0, sizeof(desc));
    int is_ss = dev->speed >= USB_SPEED_SUPER;
    u16 wval = (u16)((is_ss ? USB_DESC_SS_HUB : USB_DESC_HUB) << 8);
    u16 wlen = is_ss ? 12u : 9u;
    int err = control_transfer(dev, 0xa0, 0x06, wval, 0, wlen, desc);
    if (err)
        return err;
    unsigned int nbr_ports = desc[2];
    if (nbr_ports == 0)
        return -EIO;
    if (nbr_ports > MAX_HUB_PORTS)
        nbr_ports = MAX_HUB_PORTS;
    dev->hub.num_ports = nbr_ports;
    dev->hub.characteristics = (u16)(desc[3] | ((u16)desc[4] << 8));
    dev->hub.pwr_on_2_pwr_good = desc[5];
    dev->hub.hdr_dec_lat = is_ss ? desc[7] : 0;
    if (is_ss)
        control_transfer(dev, 0x20, HUB_REQ_SET_DEPTH, (u16)dev->depth, 0, 0, 0);
    return 0;
}

static void hub_rearm(struct device *dev)
{
    if (!dev->is_hub || !dev->hub.ep || !dev->hub.status_buf || !dev->present || hc.shutting_down)
        return;
    struct endpoint *ep = dev->hub.ep;
    ring_push(&ep->ring, (u32)dev->hub.status_dma, (u32)(dev->hub.status_dma >> 32), ep->max_packet,
              TRB_TYPE(TRB_NORMAL) | TRB_IOC | TRB_ISP);
    doorbell(dev->slot, ep->dci);
}

static int hub_attach_child(struct device *hub_dev, unsigned int port)
{
    if (hub_dev->depth >= MAX_HUB_DEPTH) {
        spk_printk("usb: hub slot %u port %u exceeds max hub depth %u\n", hub_dev->slot, port,
                   (unsigned int)MAX_HUB_DEPTH);
        return -EINVAL;
    }
    if (hub_set_port_feature(hub_dev, port, HUB_FEAT_PORT_RESET))
        return -EIO;
    u16 status = 0, change = 0;
    int reset_done = 0;
    for (int attempt = 0; attempt < 50; attempt++) {
        spk_msleep(10);
        if (hc.shutting_down || !hub_dev->present)
            return -ENODEV;
        if (hub_get_port_status(hub_dev, port, &status, &change))
            return -EIO;
        if (!(status & HUB_PORT_STAT_CONNECTION))
            return -ENODEV;
        if ((change & HUB_PORT_CHG_RESET) && !(status & HUB_PORT_STAT_RESET)) {
            reset_done = 1;
            break;
        }
    }
    if (!reset_done && ((status & HUB_PORT_STAT_RESET) || !(status & HUB_PORT_STAT_ENABLE)))
        return -ETIMEDOUT;

    hub_clear_port_feature(hub_dev, port, HUB_FEAT_C_PORT_RESET);
    hub_clear_port_feature(hub_dev, port, HUB_FEAT_C_PORT_CONNECTION);
    if (hub_get_port_status(hub_dev, port, &status, &change))
        return -EIO;
    if (!(status & HUB_PORT_STAT_CONNECTION) || !(status & HUB_PORT_STAT_ENABLE))
        return -ENODEV;

    spk_msleep(10); /* USB 2.0 TRSTRCY reset recovery */

    unsigned int child_speed;
    if (hub_dev->speed >= USB_SPEED_SUPER)
        child_speed = hub_dev->speed;
    else if (status & HUB_PORT_STAT_LOW_SPEED)
        child_speed = USB_SPEED_LOW;
    else if (status & HUB_PORT_STAT_HIGH_SPEED)
        child_speed = USB_SPEED_HIGH;
    else
        child_speed = USB_SPEED_FULL;

    unsigned int port_nib = port > 15 ? 15 : port;
    unsigned int child_route = hub_dev->route | ((port_nib & 0xfu) << (hub_dev->depth * 4u));
    unsigned int child_depth = hub_dev->depth + 1u;
    unsigned int tt_slot = 0, tt_port = 0, tt_mtt = 0;
    if (child_speed == USB_SPEED_LOW || child_speed == USB_SPEED_FULL) {
        if (hub_dev->speed == USB_SPEED_HIGH) {
            tt_slot = hub_dev->slot;
            tt_port = port;
            tt_mtt = (unsigned int)hub_dev->hub.mtt;
        } else {
            tt_slot = hub_dev->tt_slot;
            tt_port = hub_dev->tt_port;
            tt_mtt = hub_dev->tt_mtt;
        }
    }

    struct device *child = attach_device(hub_dev, port, hub_dev->root_port, child_route,
                                         child_depth, child_speed, tt_slot, tt_port, tt_mtt);
    return child ? 0 : -EIO;
}

static void hub_detach_child(struct device *hub_dev, unsigned int port)
{
    struct device *child = hub_dev->hub.children[port];
    if (!child)
        return;
    hub_dev->hub.children[port] = 0;
    child->present = 0;
    spk_printk("usb: hub slot %u port %u device %04x:%04x removed\n", hub_dev->slot, port,
               child->vendor, child->product);
    device_release(child);
}

static void hub_check_port(struct device *hub_dev, unsigned int port)
{
    u16 status = 0, change = 0;
    if (hub_get_port_status(hub_dev, port, &status, &change))
        return;
    hub_clear_port_changes(hub_dev, port, change);
    int connected = (status & HUB_PORT_STAT_CONNECTION) != 0;
    if (hub_dev->hub.children[port] && (!connected || (change & HUB_PORT_CHG_CONNECTION)))
        hub_detach_child(hub_dev, port);
    if (connected && !hub_dev->hub.children[port] && !hc.shutting_down && hub_dev->present) {
        if (hub_attach_child(hub_dev, port))
            spk_printk("usb: hub slot %u port %u attach failed\n", hub_dev->slot, port);
    }
}

static void hub_check_events(struct device *hub_dev)
{
    unsigned long flags = spk_spin_lock_irqsave(&hc.pending_lock);
    u32 ports = hub_dev->hub.pending_ports;
    int hub_chg = hub_dev->hub.pending_hub_status;
    hub_dev->hub.pending_ports = 0;
    hub_dev->hub.pending_hub_status = 0;
    spk_spin_unlock_irqrestore(&hc.pending_lock, flags);

    if (hub_chg) {
        u8 hstat[4];
        if (control_transfer(hub_dev, 0xa0, 0x00, 0, 0, 4, hstat) == 0) {
            u16 hchg = (u16)(hstat[2] | ((u16)hstat[3] << 8));
            if (hchg & 0x01u)
                control_transfer(hub_dev, 0x20, 0x01, HUB_FEAT_C_HUB_LOCAL_POWER, 0, 0, 0);
            if (hchg & 0x02u)
                control_transfer(hub_dev, 0x20, 0x01, HUB_FEAT_C_HUB_OVER_CURRENT, 0, 0, 0);
        }
    }
    for (unsigned int p = 1; p <= hub_dev->hub.num_ports && p <= MAX_HUB_PORTS; p++) {
        if (hc.shutting_down || !hub_dev->present)
            break;
        if (ports & (1u << p))
            hub_check_port(hub_dev, p);
    }
    if (hub_dev->present && !hc.shutting_down)
        hub_rearm(hub_dev);
}

static void hub_start(struct device *dev)
{
    if (dev->speed >= USB_SPEED_SUPER) {
        spk_printk("usb: hub slot %u depth %u %u ports SS hdr_dec_lat %u\n", dev->slot, dev->depth,
                   dev->hub.num_ports, (unsigned int)dev->hub.hdr_dec_lat);
    } else {
        spk_printk("usb: hub slot %u depth %u %u ports %s%s\n", dev->slot, dev->depth,
                   dev->hub.num_ports, dev->speed == USB_SPEED_HIGH ? "HS" : "FS",
                   dev->hub.mtt ? " MTT" : "");
    }

    if (dev->hub.ep) {
        dev->hub.status_len = dev->hub.ep->max_packet < 64 ? 64 : dev->hub.ep->max_packet;
        dev->hub.status_buf = dma_alloc(dev->hub.status_len, 64, &dev->hub.status_dma);
    }

    for (unsigned int p = 1; p <= dev->hub.num_ports; p++)
        hub_set_port_feature(dev, p, HUB_FEAT_PORT_POWER);

    unsigned int delay_ms = (unsigned int)dev->hub.pwr_on_2_pwr_good * 2u;
    if (delay_ms < 20u)
        delay_ms = 20u;
    spk_msleep(delay_ms);

    for (unsigned int p = 1; p <= dev->hub.num_ports; p++) {
        if (hc.shutting_down || !dev->present)
            break;
        u16 status = 0, change = 0;
        if (hub_get_port_status(dev, p, &status, &change))
            continue;
        hub_clear_port_changes(dev, p, change);
        if (status & HUB_PORT_STAT_CONNECTION) {
            if (hub_attach_child(dev, p))
                spk_printk("usb: hub slot %u port %u initial attach failed\n", dev->slot, p);
        }
    }
    hub_rearm(dev);
}

/* ---- enumeration & teardown ------------------------------------------- */
static void device_release(struct device *dev)
{
    dev->present = 0;
    if (dev->is_hub) {
        for (unsigned int p = 1; p <= dev->hub.num_ports && p <= MAX_HUB_PORTS; p++) {
            if (dev->hub.children[p])
                hub_detach_child(dev, p);
        }
    }
    for (int i = 0; i < MAX_ISOCH_STREAMS; i++) {
        if (dev->isoch_streams[i])
            usb_isoch_stream_close(dev->isoch_streams[i]);
    }
    for (int i = 0; i < MAX_HIDS; i++) {
        if (dev->hid[i].input)
            spk_input_unregister(dev->hid[i].input);
        dev->hid[i].input = 0;
        if (dev->hid[i].fields)
            spk_kfree(dev->hid[i].fields);
        dev->hid[i].fields = 0;
    }
    for (unsigned int lun = 0; lun < MAX_MSC_LUNS; lun++) {
        if (dev->msc.luns[lun].blkdev)
            spk_blkdev_unregister(dev->msc.luns[lun].blkdev);
        dev->msc.luns[lun].blkdev = 0;
        dev->msc.luns[lun].active = 0;
    }
    if (dev->slot) {
        hc.by_slot[dev->slot] = 0;
        command(0, 0, TRB_TYPE(TRB_DISABLE_SLOT) | (dev->slot << 24), 0);
        hc.dcbaa[dev->slot] = 0;
        if (dev->is_hub && dev->slot <= MAX_SLOTS) {
            unsigned long flags = spk_spin_lock_irqsave(&hc.pending_lock);
            hc.pending_hubs &= ~(1ull << dev->slot);
            spk_spin_unlock_irqrestore(&hc.pending_lock, flags);
        }
    }
    for (int i = 0; i < 32; i++)
        endpoint_free(&dev->ep[i]);
    if (dev->hub.status_buf)
        spk_dma_free_coherent(dev->hub.status_buf, dev->hub.status_len);
    for (int i = 0; i < MAX_HIDS; i++)
        if (dev->hid[i].buffer)
            spk_dma_free_coherent(dev->hid[i].buffer, dev->hid[i].buffer_len);
    if (dev->msc.buffer)
        spk_dma_free_coherent(dev->msc.buffer, BOUNCE_SIZE);
    if (dev->msc.lock)
        spk_mutex_free(dev->msc.lock);
    if (dev->control_buffer)
        spk_dma_free_coherent(dev->control_buffer, 4096);
    if (dev->control_lock)
        spk_mutex_free(dev->control_lock);
    if (dev->in_ctx)
        spk_dma_free_coherent(dev->in_ctx, 33 * hc.csz);
    if (dev->out_ctx)
        spk_dma_free_coherent(dev->out_ctx, 32 * hc.csz);
    spk_kfree(dev);
}

static int port_reset(unsigned int port)
{
    u32 portsc = rd(hc.op, OP_PORTSC(port));
    if (portsc & PORT_PED)
        return 0; /* USB3 ports enable themselves after link training */
    spk_completion_reinit(hc.port_done[port]);
    wr(hc.op, OP_PORTSC(port), (portsc & PORT_PRESERVE) | PORT_PR);
    for (int attempt = 0; attempt < 10; attempt++) {
        spk_wait_for_completion_timeout(hc.port_done[port], 100);
        portsc = rd(hc.op, OP_PORTSC(port));
        if (!(portsc & PORT_PR) && (portsc & PORT_PED))
            return 0;
        if (!(portsc & PORT_CCS))
            return -ENODEV;
    }
    return -ETIMEDOUT;
}

static u16 parse_hid_report_desc_len(const u8 *d)
{
    if (d[0] < 9 || d[1] != 0x21u)
        return 0;
    unsigned int num = d[5];
    for (unsigned int i = 0; i < num; i++) {
        unsigned int off = 6u + i * 3u;
        if (off + 3u > d[0])
            break;
        if (d[off] == 0x22u)
            return (u16)(d[off + 1] | ((u16)d[off + 2] << 8));
    }
    return 0;
}

static int configure(struct device *dev, const u8 *config, unsigned int length)
{
    volatile u32 *ctrl = in_ctrl(dev);
    unsigned int add = 1, max_dci = 1;
    int hid_count = 0;
    unsigned int msc_interface = 0;
    struct endpoint *msc_in = 0, *msc_out = 0;
    int pending_hid[MAX_HIDS];
    unsigned int hid_interface[MAX_HIDS];
    for (int i = 0; i < MAX_HIDS; i++) {
        pending_hid[i] = -1;
        hid_interface[i] = 0;
    }

    int is_hub_dev = (dev->dev_class == 0x09u);
    u8 hub_iface = 0, hub_iface_proto = 0, hub_mtt_alt = 0;
    u8 hub_ep_addr = 0, hub_ep_interval = 0, hub_ep_burst = 0;
    unsigned int hub_ep_dci = 0, hub_ep_maxpkt = 0;
    u8 hub_mtt_ep_addr = 0, hub_mtt_ep_interval = 0, hub_mtt_ep_burst = 0;
    unsigned int hub_mtt_ep_dci = 0, hub_mtt_ep_maxpkt = 0;

    u8 klass = 0, subclass = 0, protocol = 0, interface = 0, alt_setting = 0;
    u16 current_hid_desc_len = 0;

    for (unsigned int i = 0; i + 2 <= length && config[i] >= 2; i += config[i]) {
        const u8 *d = config + i;
        if (i + d[0] > length)
            break;
        if (d[1] == 4 && d[0] >= 9) { /* interface */
            interface = d[2];
            alt_setting = d[3];
            klass = d[5], subclass = d[6], protocol = d[7];
            current_hid_desc_len = 0;
            if (klass == 0x09u) {
                is_hub_dev = 1;
                if (alt_setting == 0) {
                    hub_iface = interface;
                    hub_iface_proto = protocol;
                } else if (protocol == 2 && dev->speed == USB_SPEED_HIGH) {
                    hub_iface = interface;
                    hub_mtt_alt = alt_setting;
                }
            }
        } else if (d[1] == 0x21u && klass == 3 && alt_setting == 0) {
            current_hid_desc_len = parse_hid_report_desc_len(d);
        } else if (d[1] == 5 && d[0] >= 7) { /* endpoint */
            u8 address = d[2];
            unsigned int attributes = d[3] & 3u;
            u16 raw_maxpkt = (u16)(d[4] | ((u16)d[5] << 8));
            unsigned int max_packet = raw_maxpkt & 0x7ffu;
            unsigned int dci = (address & 0xfu) * 2u + ((address & 0x80u) ? 1u : 0u);
            u8 ss_burst = 0, ss_mult = 0;
            u16 ss_bytes_per_interval = 0;
            unsigned int next = i + d[0];
            if (next + 6 <= length && config[next] >= 6 && config[next + 1] == 0x30u) {
                ss_burst = config[next + 2];
                ss_mult = config[next + 3] & 0x3u;
                ss_bytes_per_interval = (u16)(config[next + 4] | ((u16)config[next + 5] << 8));
            }

            /* Auto-detect USB Audio (0x01/0x02) and USB Video (0x0E/0x02) Isoch
             * streaming alternate settings so upper layers can open them. */
            if (((klass == 0x01u && subclass == 0x02u) || (klass == 0x0eu && subclass == 0x02u)) &&
                attributes == 1u && max_packet > 0 && dev->isoch_count < MAX_ISOCH_DESC) {
                struct usb_isoch_info *info = &dev->isoch_eps[dev->isoch_count++];
                info->interface = interface;
                info->alt_setting = alt_setting;
                info->klass = klass;
                info->subclass = subclass;
                info->ep_addr = address;
                info->interval = d[6];
                info->max_packet = (u16)max_packet;
                if (dev->speed >= USB_SPEED_SUPER) {
                    info->max_burst = ss_burst;
                    info->mult = ss_mult;
                    info->max_esit = ss_bytes_per_interval
                                         ? (u32)ss_bytes_per_interval
                                         : max_packet * (ss_burst + 1u) * (ss_mult + 1u);
                } else if (dev->speed == USB_SPEED_HIGH) {
                    info->max_burst = (u8)((raw_maxpkt >> 11) & 0x3u);
                    info->mult = 0;
                    info->max_esit = max_packet * ((u32)info->max_burst + 1u);
                } else {
                    info->max_burst = 0;
                    info->mult = 0;
                    info->max_esit = max_packet;
                }
                spk_printk("usb: port %u isoch %s iface %u alt %u ep 0x%02x %s maxpkt %u "
                           "interval %u esit %u\n",
                           dev->port, klass == 0x01u ? "audio" : "video",
                           (unsigned int)info->interface, (unsigned int)info->alt_setting,
                           (unsigned int)info->ep_addr, (info->ep_addr & 0x80u) ? "IN" : "OUT",
                           (unsigned int)info->max_packet, (unsigned int)info->interval,
                           info->max_esit);
                continue;
            }

            if (klass == 0x09u && attributes == 3u && (address & 0x80u) && dci >= 2 && dci <= 31) {
                if (alt_setting == 0 && hub_ep_dci == 0) {
                    hub_ep_dci = dci;
                    hub_ep_addr = address;
                    hub_ep_maxpkt = max_packet;
                    hub_ep_interval = d[6];
                    hub_ep_burst = ss_burst;
                } else if (alt_setting == hub_mtt_alt && hub_mtt_alt != 0 && hub_mtt_ep_dci == 0) {
                    hub_mtt_ep_dci = dci;
                    hub_mtt_ep_addr = address;
                    hub_mtt_ep_maxpkt = max_packet;
                    hub_mtt_ep_interval = d[6];
                    hub_mtt_ep_burst = ss_burst;
                }
                continue;
            }

            if (alt_setting != 0)
                continue;

            int is_hid = klass == 3 && attributes == 3 && (address & 0x80u) && hid_count < MAX_HIDS;
            int is_msc = klass == 8 && subclass == 6 && protocol == 0x50u && attributes == 2;
            if (!(is_hid || is_msc) || dci < 2 || dci > 31 || dev->ep[dci].active)
                continue;
            if (endpoint_init(dev, dci, address, max_packet))
                return -ENOMEM;
            unsigned int type = attributes == 3 ? ((address & 0x80u) ? EP_TYPE_INT_IN
                                                                     : EP_TYPE_INT_OUT)
                                                : ((address & 0x80u) ? EP_TYPE_BULK_IN
                                                                     : EP_TYPE_BULK_OUT);
            fill_ep_context(dev, dci, type, max_packet,
                            attributes == 3 ? interval_exponent(dev->speed, d[6]) : 0, ss_burst);
            add |= 1u << dci;
            if (dci > max_dci)
                max_dci = dci;
            if (is_hid) {
                dev->hid[hid_count].subclass = subclass;
                dev->hid[hid_count].protocol = protocol;
                dev->hid[hid_count].desc_len = current_hid_desc_len;
                dev->hid[hid_count].ep = &dev->ep[dci];
                dev->ep[dci].hid = hid_count;
                pending_hid[hid_count] = hid_count;
                hid_interface[hid_count] = interface;
                hid_count++;
            } else if (address & 0x80u) {
                msc_in = &dev->ep[dci];
                msc_interface = interface;
            } else {
                msc_out = &dev->ep[dci];
            }
        }
    }

    if (is_hub_dev) {
        if (hub_mtt_alt != 0 && dev->speed == USB_SPEED_HIGH) {
            if (control_transfer(dev, 0x01, 0x0b, hub_mtt_alt, hub_iface, 0, 0) == 0) {
                dev->hub.mtt = 1;
                if (hub_mtt_ep_dci) {
                    hub_ep_dci = hub_mtt_ep_dci;
                    hub_ep_addr = hub_mtt_ep_addr;
                    hub_ep_maxpkt = hub_mtt_ep_maxpkt;
                    hub_ep_interval = hub_mtt_ep_interval;
                    hub_ep_burst = hub_mtt_ep_burst;
                }
            }
        } else if (dev->speed == USB_SPEED_HIGH &&
                   (dev->dev_proto == 2 || hub_iface_proto == 2)) {
            dev->hub.mtt = 1;
        }
        if (hub_read_descriptor(dev) == 0) {
            dev->is_hub = 1;
            if (hub_ep_dci >= 2 && hub_ep_dci <= 31 && !dev->ep[hub_ep_dci].active) {
                if (endpoint_init(dev, hub_ep_dci, hub_ep_addr, hub_ep_maxpkt))
                    return -ENOMEM;
                fill_ep_context(dev, hub_ep_dci, EP_TYPE_INT_IN, hub_ep_maxpkt,
                                interval_exponent(dev->speed, hub_ep_interval), hub_ep_burst);
                dev->ep[hub_ep_dci].is_hub = 1;
                dev->hub.ep = &dev->ep[hub_ep_dci];
                add |= 1u << hub_ep_dci;
                if (hub_ep_dci > max_dci)
                    max_dci = hub_ep_dci;
            }
        } else {
            spk_pr_warn("usb: failed to read hub descriptor");
        }
    }

    if (add == 1 && !dev->is_hub)
        return 0; /* nothing this driver handles */

    ctrl[0] = 0;
    ctrl[1] = add;
    fill_slot_context(dev, max_dci);
    u32 cmd_type = add > 1 ? TRB_CONFIGURE_EP : TRB_EVALUATE_CONTEXT;
    int error = command((u32)dev->in_ctx_dma, (u32)(dev->in_ctx_dma >> 32),
                        TRB_TYPE(cmd_type) | (dev->slot << 24), 0);
    if (error)
        return error;

    for (int i = 0; i < hid_count; i++)
        if (pending_hid[i] >= 0)
            hid_start(dev, i, hid_interface[i]);
    if (msc_in && msc_out) {
        dev->msc.active = 1;
        dev->msc.interface = msc_interface;
        dev->msc.in = msc_in;
        dev->msc.out = msc_out;
        if (msc_start(dev))
            spk_pr_warn("usb: mass-storage device did not initialize");
    }
    return 0;
}

static void format_phys(struct device *dev, struct device *parent_hub, unsigned int port)
{
    unsigned int n = 0;
    if (parent_hub) {
        for (; parent_hub->phys[n] && n < sizeof(dev->phys) - 4; n++)
            dev->phys[n] = parent_hub->phys[n];
        dev->phys[n++] = '.';
    } else {
        const char prefix[] = "usb-xhci/port";
        for (; prefix[n] && n < sizeof(dev->phys) - 4; n++)
            dev->phys[n] = prefix[n];
    }
    if (port >= 10 && n < sizeof(dev->phys) - 2)
        dev->phys[n++] = (char)('0' + port / 10);
    if (n < sizeof(dev->phys) - 1)
        dev->phys[n++] = (char)('0' + port % 10);
    dev->phys[n] = 0;
}

static struct device *attach_device(struct device *parent_hub, unsigned int port,
                                    unsigned int root_port, unsigned int route, unsigned int depth,
                                    unsigned int speed, unsigned int tt_slot, unsigned int tt_port,
                                    unsigned int tt_mtt)
{
    struct device *dev = spk_kzalloc(sizeof(*dev));
    if (!dev)
        return 0;
    dev->port = port;
    dev->root_port = root_port;
    dev->route = route;
    dev->depth = depth;
    dev->speed = speed;
    dev->tt_slot = tt_slot;
    dev->tt_port = tt_port;
    dev->tt_mtt = tt_mtt;
    format_phys(dev, parent_hub, port);

    dev->control_lock = spk_mutex_alloc();
    dev->out_ctx = dma_alloc(32 * hc.csz, 64, &dev->out_ctx_dma);
    dev->in_ctx = dma_alloc(33 * hc.csz, 64, &dev->in_ctx_dma);
    dev->control_buffer = dma_alloc(4096, 64, &dev->control_dma);
    if (!dev->control_lock || !dev->out_ctx || !dev->in_ctx || !dev->control_buffer) {
        device_release(dev);
        return 0;
    }

    unsigned int slot = 0;
    int error = command(0, 0, TRB_TYPE(TRB_ENABLE_SLOT), &slot);
    if (error || slot == 0 || slot > hc.max_slots || slot > MAX_SLOTS) {
        device_release(dev);
        return 0;
    }
    dev->slot = slot;
    hc.dcbaa[slot] = dev->out_ctx_dma;
    hc.by_slot[slot] = dev;

    /* Default control pipe: 8 bytes for low/full speed until the device
     * descriptor says otherwise, 64 for high speed, 512 for SuperSpeed. */
    unsigned int max_packet = dev->speed >= USB_SPEED_SUPER ? 512
                              : dev->speed == USB_SPEED_HIGH ? 64
                                                             : 8;
    if (endpoint_init(dev, 1, 0, max_packet)) {
        device_release(dev);
        return 0;
    }
    volatile u32 *ctrl = in_ctrl(dev);
    ctrl[0] = 0;
    ctrl[1] = 3; /* A0 slot, A1 EP0 */
    fill_slot_context(dev, 1);
    fill_ep_context(dev, 1, EP_TYPE_CONTROL, max_packet, 0, 0);
    error = command((u32)dev->in_ctx_dma, (u32)(dev->in_ctx_dma >> 32),
                    TRB_TYPE(TRB_ADDRESS_DEVICE) | (slot << 24), 0);
    if (error) {
        device_release(dev);
        return 0;
    }

    u8 descriptor[18];
    error = control_transfer(dev, 0x80, 6, 0x0100, 0, 8, descriptor);
    if (!error && descriptor[7] && descriptor[7] != max_packet && dev->speed < USB_SPEED_HIGH) {
        max_packet = descriptor[7];
        dev->ep[1].max_packet = max_packet;
        ctrl[0] = 0;
        ctrl[1] = 2; /* evaluate EP0 */
        volatile u32 *ep0 = in_ep(dev, 1);
        ep0[1] = (ep0[1] & 0xffffu) | (max_packet << 16);
        error = command((u32)dev->in_ctx_dma, (u32)(dev->in_ctx_dma >> 32),
                        TRB_TYPE(TRB_EVALUATE_CONTEXT) | (slot << 24), 0);
    }
    if (!error)
        error = control_transfer(dev, 0x80, 6, 0x0100, 0, 18, descriptor);
    if (error) {
        device_release(dev);
        return 0;
    }
    dev->dev_class = descriptor[4];
    dev->dev_subclass = descriptor[5];
    dev->dev_proto = descriptor[6];
    dev->vendor = (u16)(descriptor[8] | ((u16)descriptor[9] << 8));
    dev->product = (u16)(descriptor[10] | ((u16)descriptor[11] << 8));

    u8 header[9];
    error = control_transfer(dev, 0x80, 6, 0x0200, 0, 9, header);
    unsigned int total = error ? 0 : (unsigned int)(header[2] | ((unsigned int)header[3] << 8));
    if (total < 9 || total > 4096) {
        device_release(dev);
        return 0;
    }
    u8 *config = spk_kmalloc(total);
    if (!config) {
        device_release(dev);
        return 0;
    }
    error = control_transfer(dev, 0x80, 6, 0x0200, 0, (u16)total, config);
    if (!error)
        error = control_transfer(dev, 0x00, 9, header[5], 0, 0, 0); /* SET_CONFIGURATION */
    if (error) {
        spk_kfree(config);
        device_release(dev);
        return 0;
    }

    spk_printk("usb: port %u speed %u device %04x:%04x class %u, slot %u (depth %u route 0x%x)\n",
               port, dev->speed, dev->vendor, dev->product, (unsigned int)dev->dev_class, slot,
               depth, route);
    dev->present = 1;
    if (parent_hub)
        parent_hub->hub.children[port] = dev;
    else
        hc.by_port[port] = dev;

    error = configure(dev, config, total);
    spk_kfree(config);
    if (error)
        spk_printk("usb: port %u configuration failed (%d)\n", port, error);
    else if (dev->is_hub)
        hub_start(dev);
    return dev;
}

static int attach(unsigned int port)
{
    int error = port_reset(port);
    if (error)
        return error;
    u32 portsc = rd(hc.op, OP_PORTSC(port));
    unsigned int speed = (portsc >> 10) & 0xfu;
    struct device *dev = attach_device(0, port, port, 0, 0, speed, 0, 0, 0);
    return dev ? 0 : -EIO;
}

static void detach(unsigned int port)
{
    struct device *dev = hc.by_port[port];
    if (!dev)
        return;
    hc.by_port[port] = 0;
    dev->present = 0;
    spk_printk("usb: port %u device %04x:%04x removed\n", port, dev->vendor, dev->product);
    device_release(dev);
}

static void check_port(unsigned int port)
{
    u32 portsc = rd(hc.op, OP_PORTSC(port));
    /* Acknowledge the change bits (write 1 to clear), keeping state bits. */
    wr(hc.op, OP_PORTSC(port), (portsc & PORT_PRESERVE) | (portsc & PORT_CHANGES));
    int connected = (portsc & PORT_CCS) != 0;
    if (hc.by_port[port] && (!connected || (portsc & PORT_CSC)))
        detach(port);
    if (connected && !hc.by_port[port]) {
        int error = attach(port);
        if (error)
            spk_printk("usb: port %u attach failed (%d)\n", port, error);
    }
}

static void port_work(void *unused)
{
    (void)unused;
    spk_mutex_lock(hc.topology_lock);
    for (;;) {
        unsigned long flags = spk_spin_lock_irqsave(&hc.pending_lock);
        u64 pending_root = hc.pending_ports;
        u64 pending_hubs = hc.pending_hubs;
        hc.pending_ports = 0;
        hc.pending_hubs = 0;
        spk_spin_unlock_irqrestore(&hc.pending_lock, flags);
        if ((!pending_root && !pending_hubs) || hc.shutting_down)
            break;
        for (unsigned int port = 1; port <= hc.max_ports; port++)
            if (pending_root & (1ull << port))
                check_port(port);
        for (unsigned int slot = 1; slot <= hc.max_slots; slot++) {
            if (!(pending_hubs & (1ull << slot)))
                continue;
            struct device *hub_dev = hc.by_slot[slot];
            if (hub_dev && hub_dev->present && hub_dev->is_hub)
                hub_check_events(hub_dev);
        }
    }
    spk_mutex_unlock(hc.topology_lock);
}

/* ---- controller bring-up -------------------------------------------------- */
static void *scratch_pages[64];

static void controller_free(void)
{
    if (hc.irq_mode == 1)
        spk_pci_disable_msi(hc.pci);
    else if (hc.irq_mode == 2)
        spk_free_irq(hc.pci);
    hc.irq_mode = 0;
    ring_free(&hc.command);
    if (hc.events)
        spk_dma_free_coherent((void *)hc.events, RING_TRBS * sizeof(struct trb));
    if (hc.erst)
        spk_dma_free_coherent(hc.erst, 64);
    for (unsigned int i = 0; i < 64; i++) {
        if (scratch_pages[i])
            spk_dma_free_coherent(scratch_pages[i], 4096);
        scratch_pages[i] = 0;
    }
    if (hc.scratch_array)
        spk_dma_free_coherent(hc.scratch_array, 8 * hc.scratch_count);
    if (hc.dcbaa)
        spk_dma_free_coherent((void *)hc.dcbaa, 8 * (MAX_SLOTS + 1));
    for (unsigned int i = 0; i <= MAX_PORTS; i++)
        if (hc.port_done[i])
            spk_completion_free(hc.port_done[i]);
    if (hc.command_done)
        spk_completion_free(hc.command_done);
    if (hc.command_lock)
        spk_mutex_free(hc.command_lock);
    if (hc.topology_lock)
        spk_mutex_free(hc.topology_lock);
    if (hc.base)
        spk_iounmap((void *)hc.base, hc.base_len);
}

static int xhci_probe(struct spk_pci_device *pci)
{
    if (hc.pci)
        return -EINVAL; /* one controller is enough for this driver */
    memset(&hc, 0, sizeof(hc));
    hc.pci = pci;
    hc.isoch_ops = &usb_isoch_driver_ops;
    int error = spk_pci_enable_device(pci);
    if (error)
        return error;
    spk_pci_set_master(pci);
    hc.base_len = spk_pci_resource_len(pci, 0);
    hc.base = spk_ioremap(spk_pci_resource_start(pci, 0), hc.base_len);
    if (!hc.base)
        return -ENOMEM;
    unsigned int caplen = rd(hc.base, CAP_CAPLENGTH) & 0xffu;
    hc.op = hc.base + caplen;
    hc.rt = hc.base + (rd(hc.base, CAP_RTSOFF) & ~0x1fu); /* interrupter 0 at +0x20 */
    hc.db = hc.base + (rd(hc.base, CAP_DBOFF) & ~0x3u);
    u32 params1 = rd(hc.base, CAP_HCSPARAMS1);
    u32 params2 = rd(hc.base, CAP_HCSPARAMS2);
    hc.max_slots = params1 & 0xffu;
    hc.max_ports = params1 >> 24;
    if (hc.max_slots > MAX_SLOTS)
        hc.max_slots = MAX_SLOTS;
    if (hc.max_ports > MAX_PORTS)
        hc.max_ports = MAX_PORTS;
    hc.csz = (rd(hc.base, CAP_HCCPARAMS1) & (1u << 2)) ? 64 : 32;
    if (caplen >= 0x20u)
        hc.lec = (rd(hc.base, CAP_HCCPARAMS2) & (1u << 5)) != 0;
    hc.scratch_count = ((params2 >> 21) & 0x1fu) << 5 | (params2 >> 27);

    hc.command_lock = spk_mutex_alloc();
    hc.topology_lock = spk_mutex_alloc();
    hc.command_done = spk_completion_alloc();
    for (unsigned int i = 1; i <= hc.max_ports; i++)
        hc.port_done[i] = spk_completion_alloc();
    if (!hc.command_lock || !hc.topology_lock || !hc.command_done)
        goto nomem;

    /* Halt and reset. */
    wr(hc.op, OP_USBCMD, rd(hc.op, OP_USBCMD) & ~CMD_RS);
    if (wait_bits(hc.op, OP_USBSTS, STS_HCH, STS_HCH, 100))
        goto timeout;
    wr(hc.op, OP_USBCMD, CMD_HCRST);
    if (wait_bits(hc.op, OP_USBCMD, CMD_HCRST, 0, 1000) ||
        wait_bits(hc.op, OP_USBSTS, STS_CNR, 0, 1000))
        goto timeout;
    wr(hc.op, OP_CONFIG, hc.max_slots);

    hc.dcbaa = dma_alloc(8 * (MAX_SLOTS + 1), 64, &hc.dcbaa_dma);
    if (!hc.dcbaa)
        goto nomem;
    if (hc.scratch_count) {
        if (hc.scratch_count > 64)
            goto nomem;
        hc.scratch_array = dma_alloc(8 * hc.scratch_count, 64, &hc.scratch_array_dma);
        if (!hc.scratch_array)
            goto nomem;
        for (unsigned int i = 0; i < hc.scratch_count; i++) {
            u64 page;
            scratch_pages[i] = dma_alloc(4096, 4096, &page);
            if (!scratch_pages[i])
                goto nomem;
            hc.scratch_array[i] = page;
        }
        hc.dcbaa[0] = hc.scratch_array_dma;
    }
    wr64(hc.op, OP_DCBAAP, hc.dcbaa_dma);

    if (ring_init(&hc.command))
        goto nomem;
    wr64(hc.op, OP_CRCR, hc.command.dma | 1);

    hc.events = dma_alloc(RING_TRBS * sizeof(struct trb), 64, &hc.events_dma);
    hc.erst = dma_alloc(64, 64, &hc.erst_dma);
    if (!hc.events || !hc.erst)
        goto nomem;
    hc.event_cycle = 1;
    hc.erst[0] = hc.events_dma;
    hc.erst[1] = RING_TRBS;
    wr(hc.rt, IR_ERSTSZ, 1);
    wr64(hc.rt, IR_ERDP, hc.events_dma);
    wr64(hc.rt, IR_ERSTBA, hc.erst_dma);
    wr(hc.rt, IR_IMOD, 0);

    if (spk_pci_enable_msi(pci, xhci_irq, 0, 0, 0) == 0) {
        hc.irq_mode = 1;
    } else if (spk_request_irq(pci, xhci_irq, 0) == 0) {
        hc.irq_mode = 2;
    } else {
        spk_pr_err("usb: no interrupt available for the xHCI controller");
        controller_free();
        hc.pci = 0;
        return -ENODEV;
    }
    wr(hc.rt, IR_IMAN, IMAN_IE | IMAN_IP);
    wr(hc.op, OP_USBCMD, CMD_RS | CMD_INTE);
    if (wait_bits(hc.op, OP_USBSTS, STS_HCH, 0, 100))
        goto timeout;
    spk_printk("usb: xHCI %u slots %u ports, %u-byte contexts, %s interrupts\n", hc.max_slots,
               hc.max_ports, hc.csz, hc.irq_mode == 1 ? "MSI" : "INTx");

    /* Use the hotplug worker for initial enumeration too. Resetting ports
     * and waiting for command completions must not stall module loading. */
    unsigned long flags = spk_spin_lock_irqsave(&hc.pending_lock);
    int idle = hc.pending_ports == 0 && hc.pending_hubs == 0;
    for (unsigned int port = 1; port <= hc.max_ports; port++)
        if (rd(hc.op, OP_PORTSC(port)) & PORT_CCS)
            hc.pending_ports |= 1ull << port;
    int queued = idle && hc.pending_ports != 0;
    spk_spin_unlock_irqrestore(&hc.pending_lock, flags);
    if (queued)
        spk_work_schedule(port_work, 0);
    return 0;
nomem:
    spk_pr_err("usb: out of memory during controller setup");
    controller_free();
    hc.pci = 0;
    return -ENOMEM;
timeout:
    spk_pr_err("usb: controller did not respond to reset/run");
    controller_free();
    hc.pci = 0;
    return -ETIMEDOUT;
}

static void xhci_remove(struct spk_pci_device *pci)
{
    if (pci != hc.pci)
        return;
    spk_mutex_lock(hc.topology_lock);
    hc.shutting_down = 1;
    for (unsigned int port = 1; port <= hc.max_ports; port++)
        detach(port);
    spk_mutex_unlock(hc.topology_lock);
    wr(hc.op, OP_USBCMD, 0);
    wait_bits(hc.op, OP_USBSTS, STS_HCH, STS_HCH, 100);
    controller_free();
    hc.pci = 0;
}

static const struct spk_pci_device_id xhci_ids[] = {
    /* Any vendor: PCI class 0x0c0330 (serial bus, USB, xHCI). */
    {SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0x0c0330, 0xffffff, 0},
    {0, 0, 0, 0, 0, 0, 0},
};

static const struct spk_pci_driver xhci_driver = {
    .name = "xhci_hcd",
    .id_table = xhci_ids,
    .probe = xhci_probe,
    .remove = xhci_remove,
};

static int usb_init(void)
{
    if (spk_hal_version() < 1) {
        spk_pr_err("usb: kernel HAL too old");
        return -ENODEV;
    }
    return spk_pci_driver_register(&xhci_driver);
}

static void usb_exit(void)
{
    spk_pci_driver_unregister(&xhci_driver);
}

SPK_MODULE("usb", "1.1", "GPL", usb_init, usb_exit);
