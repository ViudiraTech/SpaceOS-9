/*
 *
 *       modules/igc/igc.c
 *       Intel I225 / I226 2.5GbE PCIe Ethernet driver module
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

#include "spk/module.h"

#define IGC_DRIVER_NAME "igc"
#define IGC_MAX_ADAPTERS 8

#define IGC_RING_COUNT 64u
#define IGC_BUF_SIZE 2048u
#define IGC_ETH_ZLEN 60u
#define IGC_ETH_DATA_LEN 1500u
#define IGC_DEFAULT_BAR_SIZE 0x20000UL

#define IFF_PROMISC 0x100u
#define IFF_ALLMULTI 0x200u

/* Intel I225/I226 register map (drivers/net/ethernet/intel/igc/igc_regs.h) */
#define IGC_CTRL 0x0000u
#define IGC_STATUS 0x0008u
#define IGC_CTRL_EXT 0x0018u
#define IGC_RCTL 0x0100u
#define IGC_TCTL 0x0400u
#define IGC_TIPG 0x0410u

/* Interrupt registers */
#define IGC_ICR 0x1500u
#define IGC_ICS 0x1504u
#define IGC_IMS 0x1508u
#define IGC_IMC 0x150cu
#define IGC_IAM 0x1510u
#define IGC_GPIE 0x1514u
#define IGC_EICS 0x1520u
#define IGC_EIMS 0x1524u
#define IGC_EIMC 0x1528u
#define IGC_EIAC 0x152cu
#define IGC_EIAM 0x1530u
#define IGC_EICR 0x1580u
#define IGC_IVAR0 0x1700u
#define IGC_IVAR_MISC 0x1740u

/* Address filter & multicast table */
#define IGC_MTA 0x5200u
#define IGC_RAL0 0x5400u
#define IGC_RAH0 0x5404u

/* Advanced RX Queue 0 registers */
#define IGC_RDBAL0 0xc000u
#define IGC_RDBAH0 0xc004u
#define IGC_RDLEN0 0xc008u
#define IGC_SRRCTL0 0xc00cu
#define IGC_RDH0 0xc010u
#define IGC_RDT0 0xc018u
#define IGC_RXDCTL0 0xc028u

/* Advanced TX Queue 0 registers */
#define IGC_TDBAL0 0xe000u
#define IGC_TDBAH0 0xe004u
#define IGC_TDLEN0 0xe008u
#define IGC_TDH0 0xe010u
#define IGC_TDT0 0xe018u
#define IGC_TXDCTL0 0xe028u

/* CTRL / CTRL_EXT / STATUS bits */
#define IGC_CTRL_SLU (1u << 6)
#define IGC_CTRL_RST (1u << 26)
#define IGC_STATUS_LU (1u << 1)
#define IGC_CTRL_EXT_DRV_LOAD (1u << 28)

/* RCTL bits */
#define IGC_RCTL_EN (1u << 1)
#define IGC_RCTL_UPE (1u << 3)
#define IGC_RCTL_MPE (1u << 4)
#define IGC_RCTL_BAM (1u << 15)
#define IGC_RCTL_SECRC (1u << 26)

/* TCTL bits */
#define IGC_TCTL_EN (1u << 1)
#define IGC_TCTL_PSP (1u << 3)
#define IGC_TCTL_CT (0x0fu << 4)
#define IGC_TCTL_COLD (0x3fu << 12)
#define IGC_TIPG_DEFAULT (8u | (8u << 10) | (6u << 20))

/* RAH bits */
#define IGC_RAH_AV (1u << 31)

/* SRRCTL / RXDCTL / TXDCTL bits */
#define IGC_SRRCTL_BSIZEPKT_2K 2u
#define IGC_SRRCTL_DESCTYPE_ADV_ONEBUF (1u << 25)
#define IGC_SRRCTL_DROP_EN (1u << 31)
#define IGC_RXDCTL_QUEUE_ENABLE (1u << 25)
#define IGC_TXDCTL_QUEUE_ENABLE (1u << 25)
#define IGC_TXDCTL_THRESHOLDS (8u | (1u << 8) | (1u << 16))

/* Interrupt mask bits */
#define IGC_GPIE_MSIX_MODE (1u << 4)
#define IGC_GPIE_EIAME (1u << 30)
#define IGC_GPIE_PBA (1u << 31)
#define IGC_IVAR_VALID 0x80u
#define IGC_IMS_TXDW (1u << 0)
#define IGC_IMS_LSC (1u << 2)
#define IGC_IMS_RXDMT0 (1u << 4)
#define IGC_IMS_RXO (1u << 6)
#define IGC_IMS_RXT0 (1u << 7)
#define IGC_IMS_DRSTA (1u << 30)
#define IGC_IMS_ENABLE                                                         \
    (IGC_IMS_TXDW | IGC_IMS_LSC | IGC_IMS_RXDMT0 | IGC_IMS_RXO |               \
     IGC_IMS_RXT0 | IGC_IMS_DRSTA)
#define IGC_EIMS_VEC0 (1u << 0)
#define IGC_EIMS_OTHER (1u << 31)

/* Advanced TX descriptor bits */
#define IGC_ADVTXD_DTYP_DATA 0x00300000u
#define IGC_ADVTXD_DCMD_EOP 0x01000000u
#define IGC_ADVTXD_DCMD_IFCS 0x02000000u
#define IGC_ADVTXD_DCMD_RS 0x08000000u
#define IGC_ADVTXD_DCMD_DEXT 0x20000000u
#define IGC_ADVTXD_PAYLEN_SHIFT 14u
#define IGC_TXD_STAT_DD 0x00000001u

/* Advanced RX descriptor writeback bits */
#define IGC_RXD_STAT_DD 0x00000001u
#define IGC_RXD_STAT_EOP 0x00000002u
#define IGC_RXDEXT_STATERR_RXE 0xe0000000u

struct igc_adv_tx_desc {
    unsigned long long buffer_addr;
    unsigned int cmd_type_len;
    unsigned int olinfo_status;
};

union igc_adv_rx_desc {
    struct {
        unsigned long long pkt_addr;
        unsigned long long hdr_addr;
    } read;
    struct {
        unsigned int rss_type_info;
        unsigned int rss_hash;
        unsigned int status_error;
        unsigned short length;
        unsigned short vlan;
    } wb;
};

_Static_assert(sizeof(struct igc_adv_tx_desc) == 16,
               "igc_adv_tx_desc must be 16 bytes");
_Static_assert(sizeof(union igc_adv_rx_desc) == 16,
               "igc_adv_rx_desc must be 16 bytes");

struct igc_adapter {
    struct spk_pci_device *pci;
    struct spk_netdev *netdev;
    struct spk_napi *napi;
    void *mmio;
    unsigned long mmio_len;
    unsigned int device_id;
    unsigned char mac[6];
    struct igc_adv_tx_desc *tx_ring;
    union igc_adv_rx_desc *rx_ring;
    unsigned char *tx_buffers;
    unsigned char *rx_buffers;
    unsigned long long tx_ring_dma;
    unsigned long long rx_ring_dma;
    unsigned long long tx_buffers_dma;
    unsigned long long rx_buffers_dma;
    unsigned int tx_head;
    unsigned int tx_tail;
    unsigned int rx_clean;
    unsigned int opened;
    unsigned int carrier;
    unsigned int irq_mode; /* 0 none, 1 INTx, 2 MSI, 3 MSI-X */
    unsigned long long watchdog;
    unsigned int tx_timeouts;
};

static struct igc_adapter *igc_adapters[IGC_MAX_ADAPTERS];

static unsigned int igc_rd32(struct igc_adapter *adapter, unsigned int reg)
{
    return spk_readl((const volatile void *)((unsigned char *)adapter->mmio + reg));
}

static void igc_wr32(struct igc_adapter *adapter, unsigned int reg,
                     unsigned int value)
{
    spk_writel(value, (volatile void *)((unsigned char *)adapter->mmio + reg));
}

static void igc_irq_disable(struct igc_adapter *adapter)
{
    igc_wr32(adapter, IGC_IMC, 0xffffffffu);
    igc_wr32(adapter, IGC_EIMC, 0xffffffffu);
    (void)igc_rd32(adapter, IGC_ICR);
    (void)igc_rd32(adapter, IGC_EICR);
}

static void igc_irq_enable(struct igc_adapter *adapter)
{
    if (adapter->irq_mode == 3u) {
        igc_wr32(adapter, IGC_EIMS, IGC_EIMS_VEC0 | IGC_EIMS_OTHER);
        igc_wr32(adapter, IGC_IMS, IGC_IMS_LSC | IGC_IMS_DRSTA);
    } else {
        igc_wr32(adapter, IGC_IMS, IGC_IMS_ENABLE);
    }
}

static int igc_reset_hw(struct igc_adapter *adapter)
{
    unsigned int ctrl;
    int timeout;

    igc_irq_disable(adapter);
    igc_wr32(adapter, IGC_RCTL, 0u);
    igc_wr32(adapter, IGC_TCTL, IGC_TCTL_PSP);
    (void)igc_rd32(adapter, IGC_STATUS);

    ctrl = igc_rd32(adapter, IGC_CTRL);
    igc_wr32(adapter, IGC_CTRL, ctrl | IGC_CTRL_RST);
    spk_udelay(3000);

    for (timeout = 0; timeout < 200; timeout++) {
        if ((igc_rd32(adapter, IGC_CTRL) & IGC_CTRL_RST) == 0u)
            break;
        spk_udelay(100);
    }
    if ((igc_rd32(adapter, IGC_CTRL) & IGC_CTRL_RST) != 0u)
        return -5;

    igc_irq_disable(adapter);
    ctrl = igc_rd32(adapter, IGC_CTRL_EXT);
    igc_wr32(adapter, IGC_CTRL_EXT, ctrl | IGC_CTRL_EXT_DRV_LOAD);
    ctrl = igc_rd32(adapter, IGC_CTRL);
    igc_wr32(adapter, IGC_CTRL, ctrl | IGC_CTRL_SLU);
    return 0;
}

static void igc_read_mac(struct igc_adapter *adapter, unsigned int slot)
{
    unsigned int ral = igc_rd32(adapter, IGC_RAL0);
    unsigned int rah = igc_rd32(adapter, IGC_RAH0);
    unsigned int i;
    unsigned int nonzero = 0u;

    adapter->mac[0] = (unsigned char)(ral & 0xffu);
    adapter->mac[1] = (unsigned char)((ral >> 8) & 0xffu);
    adapter->mac[2] = (unsigned char)((ral >> 16) & 0xffu);
    adapter->mac[3] = (unsigned char)((ral >> 24) & 0xffu);
    adapter->mac[4] = (unsigned char)(rah & 0xffu);
    adapter->mac[5] = (unsigned char)((rah >> 8) & 0xffu);

    for (i = 0; i < 6; i++)
        nonzero |= adapter->mac[i];
    if (nonzero == 0u || (adapter->mac[0] & 1u) != 0u ||
        (adapter->mac[0] == 0xffu && adapter->mac[1] == 0xffu)) {
        adapter->mac[0] = 0x02u;
        adapter->mac[1] = 0x80u;
        adapter->mac[2] = 0x86u;
        adapter->mac[3] = 0x22u;
        adapter->mac[4] = 0x50u;
        adapter->mac[5] = (unsigned char)(slot & 0xffu);
    }
}

static void igc_write_mac(struct igc_adapter *adapter)
{
    unsigned int ral = (unsigned int)adapter->mac[0] |
                       ((unsigned int)adapter->mac[1] << 8) |
                       ((unsigned int)adapter->mac[2] << 16) |
                       ((unsigned int)adapter->mac[3] << 24);
    unsigned int rah = (unsigned int)adapter->mac[4] |
                       ((unsigned int)adapter->mac[5] << 8) | IGC_RAH_AV;
    igc_wr32(adapter, IGC_RAL0, ral);
    igc_wr32(adapter, IGC_RAH0, rah);
}

static void igc_update_carrier(struct igc_adapter *adapter)
{
    unsigned int link = (igc_rd32(adapter, IGC_STATUS) & IGC_STATUS_LU) != 0u;
    if (link != adapter->carrier) {
        adapter->carrier = link;
        if (link)
            spk_netif_carrier_on(adapter->netdev);
        else
            spk_netif_carrier_off(adapter->netdev);
    }
}

static void igc_free_rings(struct igc_adapter *adapter)
{
    if (adapter->tx_ring) {
        spk_dma_free_coherent(adapter->tx_ring,
                              IGC_RING_COUNT * sizeof(struct igc_adv_tx_desc));
        adapter->tx_ring = 0;
    }
    if (adapter->rx_ring) {
        spk_dma_free_coherent(adapter->rx_ring,
                              IGC_RING_COUNT * sizeof(union igc_adv_rx_desc));
        adapter->rx_ring = 0;
    }
    if (adapter->tx_buffers) {
        spk_dma_free_coherent(adapter->tx_buffers,
                              IGC_RING_COUNT * IGC_BUF_SIZE);
        adapter->tx_buffers = 0;
    }
    if (adapter->rx_buffers) {
        spk_dma_free_coherent(adapter->rx_buffers,
                              IGC_RING_COUNT * IGC_BUF_SIZE);
        adapter->rx_buffers = 0;
    }
}

static int igc_alloc_rings(struct igc_adapter *adapter)
{
    unsigned int i;
    adapter->tx_ring = spk_dma_alloc_coherent(
        IGC_RING_COUNT * sizeof(struct igc_adv_tx_desc), 4096,
        &adapter->tx_ring_dma);
    adapter->rx_ring = spk_dma_alloc_coherent(
        IGC_RING_COUNT * sizeof(union igc_adv_rx_desc), 4096,
        &adapter->rx_ring_dma);
    adapter->tx_buffers = spk_dma_alloc_coherent(
        IGC_RING_COUNT * IGC_BUF_SIZE, 4096, &adapter->tx_buffers_dma);
    adapter->rx_buffers = spk_dma_alloc_coherent(
        IGC_RING_COUNT * IGC_BUF_SIZE, 4096, &adapter->rx_buffers_dma);
    if (!adapter->tx_ring || !adapter->rx_ring || !adapter->tx_buffers ||
        !adapter->rx_buffers) {
        igc_free_rings(adapter);
        return -12;
    }
    memset(adapter->tx_ring, 0,
           IGC_RING_COUNT * sizeof(struct igc_adv_tx_desc));
    memset(adapter->rx_ring, 0,
           IGC_RING_COUNT * sizeof(union igc_adv_rx_desc));
    for (i = 0; i < IGC_RING_COUNT; i++) {
        adapter->rx_ring[i].read.pkt_addr =
            adapter->rx_buffers_dma + (unsigned long long)i * IGC_BUF_SIZE;
        adapter->rx_ring[i].read.hdr_addr = 0ULL;
    }
    adapter->tx_head = 0u;
    adapter->tx_tail = 0u;
    adapter->rx_clean = 0u;
    return 0;
}

static void igc_clean_tx(struct igc_adapter *adapter)
{
    unsigned int freed = 0u;
    while (adapter->tx_tail != adapter->tx_head) {
        struct igc_adv_tx_desc *desc = &adapter->tx_ring[adapter->tx_tail];
        if ((desc->olinfo_status & IGC_TXD_STAT_DD) == 0u)
            break;
        desc->olinfo_status = 0u;
        desc->cmd_type_len = 0u;
        adapter->tx_tail = (adapter->tx_tail + 1u) % IGC_RING_COUNT;
        freed++;
    }
    if (freed != 0u)
        spk_netif_wake_queue(adapter->netdev);
}

static int igc_clean_rx(struct igc_adapter *adapter, int budget)
{
    int processed = 0;
    while (processed < budget) {
        unsigned int idx = adapter->rx_clean;
        union igc_adv_rx_desc *desc = &adapter->rx_ring[idx];
        unsigned int staterr = desc->wb.status_error;
        unsigned int length;

        if ((staterr & IGC_RXD_STAT_DD) == 0u)
            break;
        spk_mb();

        length = desc->wb.length;
        if ((staterr & IGC_RXD_STAT_EOP) != 0u &&
            (staterr & IGC_RXDEXT_STATERR_RXE) == 0u &&
            length >= 14u && length <= IGC_BUF_SIZE) {
            struct spk_skb *skb = spk_skb_alloc(64u, length);
            if (skb) {
                unsigned char *data = spk_skb_put(skb, length);
                if (!data) {
                    spk_skb_free(skb);
                } else {
                    memcpy(data, adapter->rx_buffers + idx * IGC_BUF_SIZE,
                           length);
                    if (spk_eth_type_trans(skb, adapter->netdev) == 0u)
                        spk_skb_free(skb);
                    else
                        spk_netif_rx(adapter->netdev, skb);
                }
            }
        }

        /* Re-arm advanced RX descriptor for hardware */
        desc->read.pkt_addr =
            adapter->rx_buffers_dma + (unsigned long long)idx * IGC_BUF_SIZE;
        desc->read.hdr_addr = 0ULL;
        spk_mb();

        adapter->rx_clean = (idx + 1u) % IGC_RING_COUNT;
        igc_wr32(adapter, IGC_RDT0, idx);
        processed++;
    }
    return processed;
}

static struct igc_adapter *igc_adapter_for_napi(struct spk_napi *napi)
{
    unsigned int i;
    for (i = 0; i < IGC_MAX_ADAPTERS; i++) {
        if (igc_adapters[i] && igc_adapters[i]->napi == napi)
            return igc_adapters[i];
    }
    return 0;
}

static int igc_poll(struct spk_napi *napi, int budget)
{
    struct igc_adapter *adapter = igc_adapter_for_napi(napi);
    int work;
    if (!adapter || !adapter->opened)
        return 0;
    igc_update_carrier(adapter);
    igc_clean_tx(adapter);
    work = igc_clean_rx(adapter, budget);
    if (work < budget) {
        spk_napi_complete(napi);
        if (adapter->opened)
            igc_irq_enable(adapter);
    }
    return work;
}

static void igc_intr(int irq, void *data)
{
    struct igc_adapter *adapter = data;
    unsigned int cause = 0u;
    (void)irq;
    if (!adapter || !adapter->opened)
        return;
    if (adapter->irq_mode == 3u)
        cause = igc_rd32(adapter, IGC_EICR);
    cause |= igc_rd32(adapter, IGC_ICR);
    if (cause == 0u)
        return;
    igc_irq_disable(adapter);
    spk_napi_schedule(adapter->napi);
}

static void igc_watchdog(void *data)
{
    struct igc_adapter *adapter = data;
    if (!adapter || !adapter->opened)
        return;
    igc_update_carrier(adapter);
    spk_napi_schedule(adapter->napi);
    adapter->watchdog = spk_timer_add(
        adapter->irq_mode >= 2u ? 2000000ULL : 50000ULL, igc_watchdog, adapter);
}

static int igc_request_irq(struct igc_adapter *adapter)
{
    if (spk_pci_enable_msix(adapter->pci, 1u, igc_intr, adapter) == 0) {
        adapter->irq_mode = 3u;
        return 0;
    }
    if (spk_pci_enable_msi(adapter->pci, igc_intr, adapter, 0, 0) == 0) {
        adapter->irq_mode = 2u;
        return 0;
    }
    if (spk_request_irq(adapter->pci, igc_intr, adapter) == 0) {
        adapter->irq_mode = 1u;
        return 0;
    }
    return -5;
}

static void igc_release_irq(struct igc_adapter *adapter)
{
    if (adapter->irq_mode == 3u)
        spk_pci_disable_msix(adapter->pci);
    else if (adapter->irq_mode == 2u)
        spk_pci_disable_msi(adapter->pci);
    else if (adapter->irq_mode == 1u)
        spk_free_irq(adapter->pci);
    adapter->irq_mode = 0u;
}

static void igc_configure_queues(struct igc_adapter *adapter)
{
    unsigned int i;
    int timeout;

    /* Clear multicast table & write station MAC */
    for (i = 0; i < 128u; i++)
        igc_wr32(adapter, IGC_MTA + i * 4u, 0u);
    igc_write_mac(adapter);

    /* Program Advanced TX Queue 0 */
    igc_wr32(adapter, IGC_TXDCTL0, 0u);
    igc_wr32(adapter, IGC_TDBAL0, (unsigned int)adapter->tx_ring_dma);
    igc_wr32(adapter, IGC_TDBAH0, (unsigned int)(adapter->tx_ring_dma >> 32));
    igc_wr32(adapter, IGC_TDLEN0,
             IGC_RING_COUNT * sizeof(struct igc_adv_tx_desc));
    igc_wr32(adapter, IGC_TDH0, 0u);
    igc_wr32(adapter, IGC_TDT0, 0u);
    igc_wr32(adapter, IGC_TIPG, IGC_TIPG_DEFAULT);
    igc_wr32(adapter, IGC_TCTL,
             IGC_TCTL_EN | IGC_TCTL_PSP | IGC_TCTL_CT | IGC_TCTL_COLD);
    igc_wr32(adapter, IGC_TXDCTL0,
             IGC_TXDCTL_THRESHOLDS | IGC_TXDCTL_QUEUE_ENABLE);
    for (timeout = 0; timeout < 100; timeout++) {
        if ((igc_rd32(adapter, IGC_TXDCTL0) & IGC_TXDCTL_QUEUE_ENABLE) != 0u)
            break;
        spk_udelay(50);
    }

    /* Program Advanced RX Queue 0 */
    igc_wr32(adapter, IGC_RXDCTL0, 0u);
    igc_wr32(adapter, IGC_RDBAL0, (unsigned int)adapter->rx_ring_dma);
    igc_wr32(adapter, IGC_RDBAH0, (unsigned int)(adapter->rx_ring_dma >> 32));
    igc_wr32(adapter, IGC_RDLEN0,
             IGC_RING_COUNT * sizeof(union igc_adv_rx_desc));
    igc_wr32(adapter, IGC_SRRCTL0,
             IGC_SRRCTL_BSIZEPKT_2K | IGC_SRRCTL_DESCTYPE_ADV_ONEBUF |
                 IGC_SRRCTL_DROP_EN);
    igc_wr32(adapter, IGC_RDH0, 0u);
    igc_wr32(adapter, IGC_RDT0, IGC_RING_COUNT - 1u);
    igc_wr32(adapter, IGC_RXDCTL0, IGC_RXDCTL_QUEUE_ENABLE);
    for (timeout = 0; timeout < 100; timeout++) {
        if ((igc_rd32(adapter, IGC_RXDCTL0) & IGC_RXDCTL_QUEUE_ENABLE) != 0u)
            break;
        spk_udelay(50);
    }
    igc_wr32(adapter, IGC_RCTL, IGC_RCTL_EN | IGC_RCTL_BAM | IGC_RCTL_SECRC);
}

static int igc_open(struct spk_netdev *netdev)
{
    struct igc_adapter *adapter = spk_netdev_priv(netdev);

    if (adapter->opened)
        return 0;
    if (igc_alloc_rings(adapter) != 0)
        return -12;
    if (igc_reset_hw(adapter) != 0) {
        igc_free_rings(adapter);
        return -5;
    }

    igc_configure_queues(adapter);
    adapter->opened = 1u;

    if (igc_request_irq(adapter) != 0) {
        adapter->opened = 0u;
        igc_wr32(adapter, IGC_RCTL, 0u);
        igc_wr32(adapter, IGC_TCTL, 0u);
        igc_free_rings(adapter);
        return -5;
    }

    if (adapter->irq_mode == 3u) {
        /* Route RX0, TX0, and Other causes to MSI-X vector 0 */
        igc_wr32(adapter, IGC_GPIE,
                 IGC_GPIE_MSIX_MODE | IGC_GPIE_EIAME | IGC_GPIE_PBA);
        igc_wr32(adapter, IGC_IVAR0,
                 IGC_IVAR_VALID | (IGC_IVAR_VALID << 8));
        igc_wr32(adapter, IGC_IVAR_MISC, IGC_IVAR_VALID << 8);
        igc_wr32(adapter, IGC_EIAC, IGC_EIMS_VEC0);
        igc_wr32(adapter, IGC_EIAM, IGC_EIMS_VEC0);
    }

    igc_irq_enable(adapter);
    adapter->carrier = 0u;
    igc_watchdog(adapter);
    return 0;
}

static int igc_stop(struct spk_netdev *netdev)
{
    struct igc_adapter *adapter = spk_netdev_priv(netdev);
    unsigned int rctl, tctl;
    if (!adapter->opened)
        return 0;
    adapter->opened = 0u;
    igc_irq_disable(adapter);
    igc_release_irq(adapter);
    if (adapter->watchdog != 0ULL) {
        spk_timer_del(adapter->watchdog);
        adapter->watchdog = 0ULL;
    }
    igc_wr32(adapter, IGC_RXDCTL0, 0u);
    igc_wr32(adapter, IGC_TXDCTL0, 0u);
    rctl = igc_rd32(adapter, IGC_RCTL);
    igc_wr32(adapter, IGC_RCTL, rctl & ~IGC_RCTL_EN);
    tctl = igc_rd32(adapter, IGC_TCTL);
    igc_wr32(adapter, IGC_TCTL, tctl & ~IGC_TCTL_EN);
    igc_free_rings(adapter);
    adapter->carrier = 0u;
    spk_netif_carrier_off(netdev);
    return 0;
}

static int igc_start_xmit(struct spk_netdev *netdev, struct spk_skb *skb)
{
    struct igc_adapter *adapter = spk_netdev_priv(netdev);
    unsigned int length = spk_skb_len(skb);
    unsigned int next = adapter->tx_head;
    unsigned int tx_len = length;
    struct igc_adv_tx_desc *desc;

    if (!adapter->opened) {
        spk_skb_free(skb);
        return 0;
    }
    if ((next + 1u) % IGC_RING_COUNT == adapter->tx_tail) {
        spk_netif_stop_queue(netdev);
        return 1;
    }
    if (length > IGC_BUF_SIZE) {
        spk_skb_free(skb);
        return 0;
    }
    if (tx_len < IGC_ETH_ZLEN) {
        memset(adapter->tx_buffers + next * IGC_BUF_SIZE, 0, IGC_ETH_ZLEN);
        tx_len = IGC_ETH_ZLEN;
    }
    memcpy(adapter->tx_buffers + next * IGC_BUF_SIZE, spk_skb_data(skb), length);

    desc = &adapter->tx_ring[next];
    desc->buffer_addr =
        adapter->tx_buffers_dma + (unsigned long long)next * IGC_BUF_SIZE;
    desc->olinfo_status = tx_len << IGC_ADVTXD_PAYLEN_SHIFT;
    spk_mb();
    desc->cmd_type_len = tx_len | IGC_ADVTXD_DTYP_DATA | IGC_ADVTXD_DCMD_DEXT |
                         IGC_ADVTXD_DCMD_EOP | IGC_ADVTXD_DCMD_IFCS |
                         IGC_ADVTXD_DCMD_RS;
    spk_mb();

    adapter->tx_head = (next + 1u) % IGC_RING_COUNT;
    igc_wr32(adapter, IGC_TDT0, adapter->tx_head);
    spk_skb_free(skb);
    return 0;
}

static void igc_set_rx_mode(struct spk_netdev *netdev)
{
    struct igc_adapter *adapter = spk_netdev_priv(netdev);
    unsigned int flags = spk_netdev_get_flags(netdev);
    unsigned int rctl = igc_rd32(adapter, IGC_RCTL);
    rctl &= ~(IGC_RCTL_UPE | IGC_RCTL_MPE);
    if (flags & IFF_PROMISC)
        rctl |= IGC_RCTL_UPE | IGC_RCTL_MPE;
    else if (flags & IFF_ALLMULTI)
        rctl |= IGC_RCTL_MPE;
    igc_wr32(adapter, IGC_RCTL, rctl);
}

static int igc_set_mac(struct spk_netdev *netdev, const unsigned char *address)
{
    struct igc_adapter *adapter = spk_netdev_priv(netdev);
    memcpy(adapter->mac, address, 6);
    igc_write_mac(adapter);
    return 0;
}

static int igc_change_mtu(struct spk_netdev *netdev, unsigned int mtu)
{
    (void)netdev;
    if (mtu > IGC_ETH_DATA_LEN)
        return -22;
    return 0;
}

static void igc_tx_timeout(struct spk_netdev *netdev)
{
    struct igc_adapter *adapter = spk_netdev_priv(netdev);
    adapter->tx_timeouts++;
    spk_napi_schedule(adapter->napi);
}

static const struct spk_net_ops igc_net_ops = {
    .open = igc_open,
    .stop = igc_stop,
    .start_xmit = igc_start_xmit,
    .set_rx_mode = igc_set_rx_mode,
    .set_mac_address = igc_set_mac,
    .change_mtu = igc_change_mtu,
    .tx_timeout = igc_tx_timeout,
};

static int igc_probe(struct spk_pci_device *pci)
{
    struct igc_adapter *adapter;
    unsigned int slot;
    unsigned long long bar_base;
    unsigned long bar_len;
    int dev_id;

    adapter = spk_kzalloc(sizeof(*adapter));
    if (!adapter)
        return -12;
    adapter->pci = pci;

    for (slot = 0; slot < IGC_MAX_ADAPTERS; slot++) {
        if (!igc_adapters[slot]) {
            igc_adapters[slot] = adapter;
            break;
        }
    }
    if (slot == IGC_MAX_ADAPTERS)
        goto fail;

    if (spk_pci_enable_device(pci) != 0)
        goto fail;
    spk_pci_set_master(pci);

    dev_id = spk_pci_read_config_word(pci, 0x02);
    adapter->device_id = (dev_id >= 0) ? (unsigned int)dev_id : 0u;

    bar_base = spk_pci_resource_start(pci, 0);
    if (bar_base == 0ULL)
        goto fail;
    bar_len = spk_pci_resource_len(pci, 0);
    if (bar_len < IGC_DEFAULT_BAR_SIZE)
        bar_len = IGC_DEFAULT_BAR_SIZE;
    adapter->mmio_len = bar_len;

    adapter->mmio = spk_ioremap(bar_base, adapter->mmio_len);
    if (!adapter->mmio)
        goto fail;

    if (igc_reset_hw(adapter) != 0) {
        spk_pr_err(IGC_DRIVER_NAME ": global reset timeout\n");
        goto fail;
    }
    igc_read_mac(adapter, slot);

    adapter->netdev =
        spk_netdev_alloc("eth%d", adapter->mac, 6u, adapter, &igc_net_ops);
    if (!adapter->netdev)
        goto fail;
    adapter->napi = spk_napi_add(adapter->netdev, igc_poll, 64);
    if (!adapter->napi)
        goto fail;
    if (spk_netdev_register(adapter->netdev) != 0)
        goto fail;

    spk_printk(IGC_DRIVER_NAME ": attached Intel 0x%04x MAC %02x:%02x:%02x:%02x:%02x:%02x\n",
               adapter->device_id, adapter->mac[0], adapter->mac[1],
               adapter->mac[2], adapter->mac[3], adapter->mac[4],
               adapter->mac[5]);
    return 0;

fail:
    if (slot < IGC_MAX_ADAPTERS)
        igc_adapters[slot] = 0;
    if (adapter->napi && adapter->netdev)
        spk_napi_del(adapter->netdev, adapter->napi);
    if (adapter->netdev)
        spk_netdev_free(adapter->netdev);
    if (adapter->mmio)
        spk_iounmap(adapter->mmio, adapter->mmio_len);
    spk_kfree(adapter);
    return -5;
}

static void igc_remove(struct spk_pci_device *pci)
{
    unsigned int slot;
    for (slot = 0; slot < IGC_MAX_ADAPTERS; slot++) {
        struct igc_adapter *adapter = igc_adapters[slot];
        if (!adapter || adapter->pci != pci)
            continue;
        igc_adapters[slot] = 0;
        if (adapter->netdev) {
            if (adapter->opened)
                igc_stop(adapter->netdev);
            spk_netdev_unregister(adapter->netdev);
            if (adapter->napi)
                spk_napi_del(adapter->netdev, adapter->napi);
            spk_netdev_free(adapter->netdev);
        } else {
            igc_free_rings(adapter);
        }
        if (adapter->mmio) {
            unsigned int ctrl_ext = igc_rd32(adapter, IGC_CTRL_EXT);
            igc_wr32(adapter, IGC_CTRL_EXT, ctrl_ext & ~IGC_CTRL_EXT_DRV_LOAD);
            spk_iounmap(adapter->mmio, adapter->mmio_len);
        }
        spk_kfree(adapter);
        return;
    }
}

static const struct spk_pci_device_id igc_ids[] = {
    { 0x8086u, 0x15f2u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* I225-LM */
    { 0x8086u, 0x15f3u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* I225-V */
    { 0x8086u, 0x15f8u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* I225-I */
    { 0x8086u, 0x3100u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* I225-K */
    { 0x8086u, 0x3101u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* I225-K2 */
    { 0x8086u, 0x0d9fu, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* I225-IT */
    { 0x8086u, 0x125bu, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* I226-LM */
    { 0x8086u, 0x125cu, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* I226-V */
    { 0x8086u, 0x125du, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* I226-IT */
    { 0x8086u, 0x5502u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* I226-LMvP */
    { 0x8086u, 0x5503u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* I226-K */
    { 0, 0, 0, 0, 0, 0, 0 },
};

static const struct spk_pci_driver igc_pci_driver = {
    .name = IGC_DRIVER_NAME,
    .id_table = igc_ids,
    .probe = igc_probe,
    .remove = igc_remove,
};

static int igc_init(void)
{
    int result = spk_pci_driver_register(&igc_pci_driver);
    if (result != 0)
        spk_pr_err(IGC_DRIVER_NAME ": PCI driver registration failed\n");
    return result;
}

static void igc_exit(void)
{
    spk_pci_driver_unregister(&igc_pci_driver);
}

SPK_MODULE("igc", "1.0", "GPL", igc_init, igc_exit);
