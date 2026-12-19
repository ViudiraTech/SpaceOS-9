/*
 *
 *       modules/r8169/r8169.c
 *       Realtek RTL8169 / RTL8168 / RTL8111 / RTL8125 / RTL8126 PCIe NIC module
 *
 *       2026/12/18 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

#include "spk/module.h"

#define RTL_DRIVER_NAME "r8169"
#define RTL_MAX_ADAPTERS 8

#define RTL_RING_COUNT 64u
#define RTL_BUF_SIZE 2048u
#define RTL_ETH_ZLEN 60u
#define RTL_ETH_DATA_LEN 1500u
#define RTL_RX_MAX_SIZE RTL_BUF_SIZE
#define RTL_MTPS_EARLY_SIZE 0x27u
#define RTL_MTPS_TX_PACKET_MAX (8064u >> 7)

#define IFF_PROMISC 0x100u
#define IFF_ALLMULTI 0x200u

/* Realtek MMIO register offsets */
#define RTL_IDR0 0x00u
#define RTL_IDR4 0x04u
#define RTL_MAR0 0x08u
#define RTL_MAR4 0x0cu
#define RTL_TNPDS_LO 0x20u
#define RTL_TNPDS_HI 0x24u
#define RTL_THPDS_LO 0x28u
#define RTL_THPDS_HI 0x2cu
#define RTL_INT_CFG0_8125 0x34u
#define RTL_CMD 0x37u
#define RTL_TPPOLL 0x38u
#define RTL_IMR_8125 0x38u
#define RTL_IMR 0x3cu
#define RTL_ISR_8125 0x3cu
#define RTL_ISR 0x3eu
#define RTL_TXCONFIG 0x40u
#define RTL_RXCONFIG 0x44u
#define RTL_CFG9346 0x50u
#define RTL_CONFIG3 0x54u
#define RTL_PHYSTATUS 0x6cu
#define RTL_ERIDR 0x70u
#define RTL_ERIAR 0x74u
#define RTL_EPHYAR 0x80u
#define RTL_TPPOLL_8125 0x90u
#define RTL_OCPDR 0xb0u
#define RTL_DLLPR 0xd0u
#define RTL_RXMAXSIZE 0xdau
#define RTL_CPLUSCMD 0xe0u
#define RTL_INTRMITIGATE 0xe2u
#define RTL_RDSAR_LO 0xe4u
#define RTL_RDSAR_HI 0xe8u
#define RTL_MTPS 0xecu
#define RTL_MISC 0xf0u
#define RTL_MISC_1 0xf2u
#define RTL_RSS_CTRL_8125 0x4500u
#define RTL_Q_NUM_CTRL_8125 0x4800u

/* ERI / OCP / EPHY helpers */
#define RTL_ERIAR_FLAG 0x80000000u
#define RTL_ERIAR_WRITE_CMD 0x80000000u
#define RTL_ERIAR_READ_CMD 0x00000000u
#define RTL_ERIAR_MASK_0001 (0x1u << 12)
#define RTL_ERIAR_MASK_0011 (0x3u << 12)
#define RTL_ERIAR_MASK_1111 (0xfu << 12)
#define RTL_OCPAR_FLAG 0x80000000u
#define RTL_EPHYAR_FLAG 0x80000000u
#define RTL_EPHYAR_WRITE_CMD 0x80000000u
#define RTL_EPHYAR_REG_SHIFT 16
#define RTL_EPHYAR_REG_MASK 0x1fu
#define RTL_EPHYAR_DATA_MASK 0xffffu

/* MISC / MISC_1 / DLLPR / Config3 bits */
#define RTL_MISC_RXDV_GATED_EN (1u << 19)
#define RTL_MISC1_PFM_D3COLD_EN (1u << 6)
#define RTL_DLLPR_PFM_EN (1u << 6)
#define RTL_DLLPR_TX_10M_PS_EN (1u << 7)
#define RTL_CFG3_RDY_TO_L23 (1u << 1)

/* Command register bits */
#define RTL_CMD_TX_EN 0x04u
#define RTL_CMD_RX_EN 0x08u
#define RTL_CMD_RESET 0x10u

/* TxPoll bits */
#define RTL_TPPOLL_NPQ 0x40u
#define RTL_TPPOLL_8125_NPQ 0x0001u

/* Cfg9346 bits */
#define RTL_CFG9346_LOCK 0x00u
#define RTL_CFG9346_UNLOCK 0xc0u

/* PHYstatus bits */
#define RTL_PHYSTAT_LINK 0x02u

/* TxConfig bits */
#define RTL_TXCFG_AUTO_FIFO (1u << 7)
#define RTL_TX_DMA_BURST (7u << 8)
#define RTL_TX_IFG_NORMAL (3u << 24)

/* RxConfig bits */
#define RTL_RX_ACCEPT_ALL_PHYS 0x01u
#define RTL_RX_ACCEPT_MY_PHYS 0x02u
#define RTL_RX_ACCEPT_MULTICAST 0x04u
#define RTL_RX_ACCEPT_BROADCAST 0x08u
#define RTL_RX_ACCEPT_OK_MASK 0x0fu
#define RTL_RX_DMA_BURST (7u << 8)
#define RTL_RX_EARLY_OFF (1u << 11)
#define RTL_RX_PAUSE_SLOT_ON (1u << 11)
#define RTL_RX_FIFO_THRESH (7u << 13)
#define RTL_RX_MULTI_EN (1u << 14)
#define RTL_RX_128_INT_EN (1u << 15)
#define RTL_RX_FETCH_DFLT_8125 (8u << 27)

/* CPlusCmd bits */
#define RTL_CPLUS_PCI_MULRW 0x0008u
#define RTL_CPLUS_RX_CSUM 0x0020u
#define RTL_CPLUS_RX_VLAN 0x0040u

/* Interrupt status/mask bits */
#define RTL_INTR_ROK 0x0001u
#define RTL_INTR_RER 0x0002u
#define RTL_INTR_TOK 0x0004u
#define RTL_INTR_TER 0x0008u
#define RTL_INTR_RDU 0x0010u
#define RTL_INTR_LINKCHG 0x0020u
#define RTL_INTR_SYSERR 0x8000u
#define RTL_INTR_ENABLE                                                        \
    (RTL_INTR_ROK | RTL_INTR_RER | RTL_INTR_TOK | RTL_INTR_TER |               \
     RTL_INTR_RDU | RTL_INTR_LINKCHG | RTL_INTR_SYSERR)

/* Descriptor flags */
#define RTL_DESC_OWN (1u << 31)
#define RTL_DESC_EOR (1u << 30)
#define RTL_DESC_FS (1u << 29)
#define RTL_DESC_LS (1u << 28)
#define RTL_RX_RES (1u << 21)
#define RTL_RX_LEN_MASK 0x3fffu

struct rtl_desc {
    unsigned int opts1;
    unsigned int opts2;
    unsigned long long addr;
};

_Static_assert(sizeof(struct rtl_desc) == 16, "rtl_desc must be 16 bytes");

struct rtl_adapter {
    struct spk_pci_device *pci;
    struct spk_netdev *netdev;
    struct spk_napi *napi;
    void *mmio;
    unsigned long mmio_len;
    unsigned int device_id;
    unsigned int xid;
    unsigned int is_8168h;
    unsigned int is_8168_pcie;
    unsigned int is_8125;
    unsigned char mac[6];
    struct rtl_desc *tx_ring;
    struct rtl_desc *rx_ring;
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
    unsigned int irq_mode; /* 0 none, 1 INTx, 2 MSI */
    unsigned long long watchdog;
    unsigned int tx_timeouts;
};

static struct rtl_adapter *rtl_adapters[RTL_MAX_ADAPTERS];

static unsigned char rtl_r8(struct rtl_adapter *adapter, unsigned int reg)
{
    return spk_readb((const volatile void *)((unsigned char *)adapter->mmio + reg));
}

static void rtl_w8(struct rtl_adapter *adapter, unsigned int reg,
                   unsigned char value)
{
    spk_writeb(value, (volatile void *)((unsigned char *)adapter->mmio + reg));
}

static unsigned short rtl_r16(struct rtl_adapter *adapter, unsigned int reg)
{
    return spk_readw((const volatile void *)((unsigned char *)adapter->mmio + reg));
}

static void rtl_w16(struct rtl_adapter *adapter, unsigned int reg,
                    unsigned short value)
{
    spk_writew(value, (volatile void *)((unsigned char *)adapter->mmio + reg));
}

static unsigned int rtl_r32(struct rtl_adapter *adapter, unsigned int reg)
{
    return spk_readl((const volatile void *)((unsigned char *)adapter->mmio + reg));
}

static void rtl_w32(struct rtl_adapter *adapter, unsigned int reg,
                    unsigned int value)
{
    spk_writel(value, (volatile void *)((unsigned char *)adapter->mmio + reg));
}

static void rtl_irq_mask_all(struct rtl_adapter *adapter)
{
    if (adapter->is_8125)
        rtl_w32(adapter, RTL_IMR_8125, 0u);
    else
        rtl_w16(adapter, RTL_IMR, 0u);
}

static void rtl_irq_enable(struct rtl_adapter *adapter)
{
    if (adapter->is_8125)
        rtl_w32(adapter, RTL_IMR_8125, RTL_INTR_ENABLE);
    else
        rtl_w16(adapter, RTL_IMR, (unsigned short)RTL_INTR_ENABLE);
}

static unsigned int rtl_irq_read_ack(struct rtl_adapter *adapter)
{
    unsigned int status;
    if (adapter->is_8125) {
        status = rtl_r32(adapter, RTL_ISR_8125);
        if (status != 0u)
            rtl_w32(adapter, RTL_ISR_8125, status);
    } else {
        status = rtl_r16(adapter, RTL_ISR);
        if (status != 0u)
            rtl_w16(adapter, RTL_ISR, (unsigned short)status);
    }
    return status;
}

static void rtl_ring_tx_doorbell(struct rtl_adapter *adapter)
{
    if (adapter->is_8125)
        rtl_w16(adapter, RTL_TPPOLL_8125, RTL_TPPOLL_8125_NPQ);
    else
        rtl_w8(adapter, RTL_TPPOLL, RTL_TPPOLL_NPQ);
}

static unsigned int rtl_desc_read_opts1(const struct rtl_desc *desc)
{
    return *(const volatile unsigned int *)&desc->opts1;
}

static void rtl_desc_write_opts1(struct rtl_desc *desc, unsigned int value)
{
    *(volatile unsigned int *)&desc->opts1 = value;
}

static int rtl_reset_hw(struct rtl_adapter *adapter)
{
    int timeout;
    rtl_irq_mask_all(adapter);
    rtl_w8(adapter, RTL_CMD, RTL_CMD_RESET);
    for (timeout = 0; timeout < 100; timeout++) {
        if ((rtl_r8(adapter, RTL_CMD) & RTL_CMD_RESET) == 0u)
            return 0;
        spk_msleep(1);
    }
    return -5;
}

static void rtl_eri_write(struct rtl_adapter *adapter, unsigned int addr,
                          unsigned int mask, unsigned int val)
{
    int i;
    rtl_w32(adapter, RTL_ERIDR, val);
    rtl_w32(adapter, RTL_ERIAR, RTL_ERIAR_WRITE_CMD | mask | addr);
    for (i = 0; i < 100; i++) {
        if ((rtl_r32(adapter, RTL_ERIAR) & RTL_ERIAR_FLAG) == 0u)
            return;
        spk_udelay(100);
    }
}

static unsigned int rtl_eri_read(struct rtl_adapter *adapter, unsigned int addr)
{
    int i;
    rtl_w32(adapter, RTL_ERIAR, RTL_ERIAR_READ_CMD | RTL_ERIAR_MASK_1111 | addr);
    for (i = 0; i < 100; i++) {
        if ((rtl_r32(adapter, RTL_ERIAR) & RTL_ERIAR_FLAG) != 0u)
            return rtl_r32(adapter, RTL_ERIDR);
        spk_udelay(100);
    }
    return 0xffffffffu;
}

static void rtl_eri_set_bits(struct rtl_adapter *adapter, unsigned int addr,
                             unsigned int bits)
{
    unsigned int val = rtl_eri_read(adapter, addr);
    rtl_eri_write(adapter, addr, RTL_ERIAR_MASK_1111, val | bits);
}

static void rtl_eri_clear_bits(struct rtl_adapter *adapter, unsigned int addr,
                               unsigned int bits)
{
    unsigned int val = rtl_eri_read(adapter, addr);
    rtl_eri_write(adapter, addr, RTL_ERIAR_MASK_1111, val & ~bits);
}

static void rtl_ephy_write(struct rtl_adapter *adapter, unsigned int reg,
                           unsigned int value)
{
    int i;
    rtl_w32(adapter, RTL_EPHYAR,
            RTL_EPHYAR_WRITE_CMD | (value & RTL_EPHYAR_DATA_MASK) |
                ((reg & RTL_EPHYAR_REG_MASK) << RTL_EPHYAR_REG_SHIFT));
    for (i = 0; i < 100; i++) {
        if ((rtl_r32(adapter, RTL_EPHYAR) & RTL_EPHYAR_FLAG) == 0u)
            break;
        spk_udelay(10);
    }
    spk_udelay(10);
}

static unsigned short rtl_ephy_read(struct rtl_adapter *adapter, unsigned int reg)
{
    int i;
    rtl_w32(adapter, RTL_EPHYAR,
            (reg & RTL_EPHYAR_REG_MASK) << RTL_EPHYAR_REG_SHIFT);
    for (i = 0; i < 100; i++) {
        unsigned int val = rtl_r32(adapter, RTL_EPHYAR);
        if ((val & RTL_EPHYAR_FLAG) != 0u)
            return (unsigned short)(val & RTL_EPHYAR_DATA_MASK);
        spk_udelay(10);
    }
    return 0xffffu;
}

static void rtl_mac_ocp_write(struct rtl_adapter *adapter, unsigned int reg,
                              unsigned int data)
{
    rtl_w32(adapter, RTL_OCPDR, RTL_OCPAR_FLAG | (reg << 15) | (data & 0xffffu));
}

static unsigned short rtl_mac_ocp_read(struct rtl_adapter *adapter,
                                       unsigned int reg)
{
    rtl_w32(adapter, RTL_OCPDR, reg << 15);
    return (unsigned short)(rtl_r32(adapter, RTL_OCPDR) & 0xffffu);
}

static void rtl_mac_ocp_modify(struct rtl_adapter *adapter, unsigned int reg,
                               unsigned short mask, unsigned short set)
{
    unsigned short data = rtl_mac_ocp_read(adapter, reg);
    rtl_mac_ocp_write(adapter, reg, (unsigned int)((data & ~mask) | set));
}

static void rtl_hw_start_8168h_1(struct rtl_adapter *adapter)
{
    static const struct {
        unsigned char reg;
        unsigned short mask;
        unsigned short set;
    } ephy[] = {
        { 0x1eu, 0x0800u, 0x0001u },
        { 0x1du, 0x0000u, 0x0800u },
        { 0x05u, 0xffffu, 0x2089u },
        { 0x06u, 0xffffu, 0x5881u },
        { 0x04u, 0xffffu, 0x854au },
        { 0x01u, 0xffffu, 0x068bu },
    };
    unsigned int i;

    for (i = 0; i < sizeof(ephy) / sizeof(ephy[0]); i++) {
        unsigned short val = rtl_ephy_read(adapter, ephy[i].reg);
        rtl_ephy_write(adapter, ephy[i].reg,
                       (unsigned int)((val & ~ephy[i].mask) | ephy[i].set));
    }

    /* FIFO sizes (rx_stat=0x08, tx_stat=0x10, rx_dyn=0x02, tx_dyn=0x06) */
    rtl_eri_write(adapter, 0xc8u, RTL_ERIAR_MASK_1111, (0x08u << 16) | 0x02u);
    rtl_eri_write(adapter, 0xe8u, RTL_ERIAR_MASK_1111, (0x10u << 16) | 0x06u);
    /* Pause flow-control thresholds (0x38, 0x48) */
    rtl_eri_write(adapter, 0xccu, RTL_ERIAR_MASK_0001, 0x38u);
    rtl_eri_write(adapter, 0xd0u, RTL_ERIAR_MASK_0001, 0x48u);

    /* Reset packet filter and program EXGMAC defaults */
    rtl_eri_clear_bits(adapter, 0xdcu, 1u);
    rtl_eri_set_bits(adapter, 0xdcu, 1u | 0x001cu);
    rtl_eri_write(adapter, 0x5f0u, RTL_ERIAR_MASK_0011, 0x4f87u);

    /* Crucial on real RTL8168H: ungate RX data-valid after UEFI/BIOS boot */
    rtl_w32(adapter, RTL_MISC, rtl_r32(adapter, RTL_MISC) & ~RTL_MISC_RXDV_GATED_EN);

    rtl_eri_write(adapter, 0xc0u, RTL_ERIAR_MASK_0011, 0x0000u);
    rtl_eri_write(adapter, 0xb8u, RTL_ERIAR_MASK_0011, 0x0000u);

    rtl_w8(adapter, RTL_DLLPR,
           (unsigned char)(rtl_r8(adapter, RTL_DLLPR) &
                           ~(RTL_DLLPR_PFM_EN | RTL_DLLPR_TX_10M_PS_EN)));
    rtl_w8(adapter, RTL_MISC_1,
           (unsigned char)(rtl_r8(adapter, RTL_MISC_1) & ~RTL_MISC1_PFM_D3COLD_EN));
    rtl_eri_clear_bits(adapter, 0x1b0u, 1u << 12);
    rtl_w8(adapter, RTL_CONFIG3,
           (unsigned char)(rtl_r8(adapter, RTL_CONFIG3) & ~RTL_CFG3_RDY_TO_L23));

    rtl_mac_ocp_modify(adapter, 0xe056u, 0x00f0u, 0x0000u);
    rtl_mac_ocp_modify(adapter, 0xe052u, 0x6000u, 0x8008u);
    rtl_mac_ocp_modify(adapter, 0xe0d6u, 0x01ffu, 0x017fu);
    rtl_mac_ocp_modify(adapter, 0xd420u, 0x0fffu, 0x047fu);
    rtl_mac_ocp_write(adapter, 0xe63eu, 0x0001u);
    rtl_mac_ocp_write(adapter, 0xe63eu, 0x0000u);
    rtl_mac_ocp_write(adapter, 0xc094u, 0x0000u);
    rtl_mac_ocp_write(adapter, 0xc09eu, 0x0000u);
}

static void rtl_read_mac(struct rtl_adapter *adapter, unsigned int slot)
{
    unsigned int lo = rtl_r32(adapter, RTL_IDR0);
    unsigned int hi = rtl_r32(adapter, RTL_IDR4);
    unsigned int i;
    unsigned int nonzero = 0u;

    adapter->mac[0] = (unsigned char)(lo & 0xffu);
    adapter->mac[1] = (unsigned char)((lo >> 8) & 0xffu);
    adapter->mac[2] = (unsigned char)((lo >> 16) & 0xffu);
    adapter->mac[3] = (unsigned char)((lo >> 24) & 0xffu);
    adapter->mac[4] = (unsigned char)(hi & 0xffu);
    adapter->mac[5] = (unsigned char)((hi >> 8) & 0xffu);

    for (i = 0; i < 6; i++)
        nonzero |= adapter->mac[i];
    if (nonzero == 0u || (adapter->mac[0] & 1u) != 0u ||
        (adapter->mac[0] == 0xffu && adapter->mac[1] == 0xffu)) {
        adapter->mac[0] = 0x02u;
        adapter->mac[1] = 0x10u;
        adapter->mac[2] = 0xecu;
        adapter->mac[3] = 0x81u;
        adapter->mac[4] = 0x69u;
        adapter->mac[5] = (unsigned char)(slot & 0xffu);
    }
}

static void rtl_write_mac(struct rtl_adapter *adapter)
{
    unsigned int lo = (unsigned int)adapter->mac[0] |
                      ((unsigned int)adapter->mac[1] << 8) |
                      ((unsigned int)adapter->mac[2] << 16) |
                      ((unsigned int)adapter->mac[3] << 24);
    unsigned int hi = (unsigned int)adapter->mac[4] |
                      ((unsigned int)adapter->mac[5] << 8);
    rtl_w8(adapter, RTL_CFG9346, RTL_CFG9346_UNLOCK);
    rtl_w32(adapter, RTL_IDR0, lo);
    rtl_w32(adapter, RTL_IDR4, hi);
    rtl_w8(adapter, RTL_CFG9346, RTL_CFG9346_LOCK);
}

static void rtl_update_carrier(struct rtl_adapter *adapter)
{
    unsigned int link = (rtl_r8(adapter, RTL_PHYSTATUS) & RTL_PHYSTAT_LINK) != 0u;
    if (link != adapter->carrier) {
        adapter->carrier = link;
        if (link)
            spk_netif_carrier_on(adapter->netdev);
        else
            spk_netif_carrier_off(adapter->netdev);
    }
}

static void rtl_free_rings(struct rtl_adapter *adapter)
{
    if (adapter->tx_ring) {
        spk_dma_free_coherent(adapter->tx_ring,
                              RTL_RING_COUNT * sizeof(struct rtl_desc));
        adapter->tx_ring = 0;
    }
    if (adapter->rx_ring) {
        spk_dma_free_coherent(adapter->rx_ring,
                              RTL_RING_COUNT * sizeof(struct rtl_desc));
        adapter->rx_ring = 0;
    }
    if (adapter->tx_buffers) {
        spk_dma_free_coherent(adapter->tx_buffers,
                              RTL_RING_COUNT * RTL_BUF_SIZE);
        adapter->tx_buffers = 0;
    }
    if (adapter->rx_buffers) {
        spk_dma_free_coherent(adapter->rx_buffers,
                              RTL_RING_COUNT * RTL_BUF_SIZE);
        adapter->rx_buffers = 0;
    }
}

static int rtl_alloc_rings(struct rtl_adapter *adapter)
{
    unsigned int i;
    adapter->tx_ring = spk_dma_alloc_coherent(
        RTL_RING_COUNT * sizeof(struct rtl_desc), 4096, &adapter->tx_ring_dma);
    adapter->rx_ring = spk_dma_alloc_coherent(
        RTL_RING_COUNT * sizeof(struct rtl_desc), 4096, &adapter->rx_ring_dma);
    adapter->tx_buffers = spk_dma_alloc_coherent(
        RTL_RING_COUNT * RTL_BUF_SIZE, 4096, &adapter->tx_buffers_dma);
    adapter->rx_buffers = spk_dma_alloc_coherent(
        RTL_RING_COUNT * RTL_BUF_SIZE, 4096, &adapter->rx_buffers_dma);
    if (!adapter->tx_ring || !adapter->rx_ring || !adapter->tx_buffers ||
        !adapter->rx_buffers) {
        rtl_free_rings(adapter);
        return -12;
    }
    memset(adapter->tx_ring, 0, RTL_RING_COUNT * sizeof(struct rtl_desc));
    memset(adapter->rx_ring, 0, RTL_RING_COUNT * sizeof(struct rtl_desc));
    for (i = 0; i < RTL_RING_COUNT; i++) {
        unsigned int eor = (i == RTL_RING_COUNT - 1u) ? RTL_DESC_EOR : 0u;
        adapter->rx_ring[i].addr = adapter->rx_buffers_dma + (unsigned long long)i * RTL_BUF_SIZE;
        adapter->rx_ring[i].opts2 = 0u;
        adapter->rx_ring[i].opts1 = RTL_DESC_OWN | eor | RTL_BUF_SIZE;
    }
    adapter->tx_head = 0u;
    adapter->tx_tail = 0u;
    adapter->rx_clean = 0u;
    return 0;
}

static void rtl_clean_tx(struct rtl_adapter *adapter)
{
    unsigned int freed = 0u;
    while (adapter->tx_tail != adapter->tx_head) {
        struct rtl_desc *desc = &adapter->tx_ring[adapter->tx_tail];
        if ((rtl_desc_read_opts1(desc) & RTL_DESC_OWN) != 0u)
            break;
        rtl_desc_write_opts1(desc, 0u);
        desc->opts2 = 0u;
        adapter->tx_tail = (adapter->tx_tail + 1u) % RTL_RING_COUNT;
        freed++;
    }
    if (freed != 0u)
        spk_netif_wake_queue(adapter->netdev);
}

static int rtl_clean_rx(struct rtl_adapter *adapter, int budget)
{
    int processed = 0;
    while (processed < budget) {
        unsigned int idx = adapter->rx_clean;
        struct rtl_desc *desc = &adapter->rx_ring[idx];
        unsigned int opts1 = rtl_desc_read_opts1(desc);
        unsigned int eor = (idx == RTL_RING_COUNT - 1u) ? RTL_DESC_EOR : 0u;

        if ((opts1 & RTL_DESC_OWN) != 0u)
            break;
        spk_mb();

        if ((opts1 & RTL_RX_RES) == 0u &&
            (opts1 & (RTL_DESC_FS | RTL_DESC_LS)) == (RTL_DESC_FS | RTL_DESC_LS)) {
            unsigned int length = opts1 & RTL_RX_LEN_MASK;
            if (length > 4u)
                length -= 4u; /* strip 4-byte Ethernet FCS */
            if (length >= 14u && length <= RTL_BUF_SIZE) {
                struct spk_skb *skb = spk_skb_alloc(64u, length);
                if (skb) {
                    unsigned char *data = spk_skb_put(skb, length);
                    if (!data) {
                        spk_skb_free(skb);
                    } else {
                        memcpy(data, adapter->rx_buffers + idx * RTL_BUF_SIZE,
                               length);
                        if (spk_eth_type_trans(skb, adapter->netdev) == 0u)
                            spk_skb_free(skb);
                        else
                            spk_netif_rx(adapter->netdev, skb);
                    }
                }
            }
        }

        /* Refill RX descriptor */
        desc->addr = adapter->rx_buffers_dma + (unsigned long long)idx * RTL_BUF_SIZE;
        desc->opts2 = 0u;
        spk_mb();
        rtl_desc_write_opts1(desc, RTL_DESC_OWN | eor | RTL_BUF_SIZE);

        adapter->rx_clean = (idx + 1u) % RTL_RING_COUNT;
        processed++;
    }
    return processed;
}

static struct rtl_adapter *rtl_adapter_for_napi(struct spk_napi *napi)
{
    unsigned int i;
    for (i = 0; i < RTL_MAX_ADAPTERS; i++) {
        if (rtl_adapters[i] && rtl_adapters[i]->napi == napi)
            return rtl_adapters[i];
    }
    return 0;
}

static int rtl_poll(struct spk_napi *napi, int budget)
{
    struct rtl_adapter *adapter = rtl_adapter_for_napi(napi);
    int work;
    if (!adapter || !adapter->opened)
        return 0;
    rtl_update_carrier(adapter);
    rtl_clean_tx(adapter);
    work = rtl_clean_rx(adapter, budget);
    if (work < budget) {
        spk_napi_complete(napi);
        if (adapter->opened)
            rtl_irq_enable(adapter);
    }
    return work;
}

static void rtl_intr(int irq, void *data)
{
    struct rtl_adapter *adapter = data;
    unsigned int status;
    (void)irq;
    if (!adapter || !adapter->opened)
        return;
    status = rtl_irq_read_ack(adapter);
    if (status == 0u || status == 0xffffu || status == 0xffffffffu)
        return;
    rtl_irq_mask_all(adapter);
    spk_napi_schedule(adapter->napi);
}

static void rtl_watchdog(void *data)
{
    struct rtl_adapter *adapter = data;
    if (!adapter || !adapter->opened)
        return;
    rtl_update_carrier(adapter);
    spk_napi_schedule(adapter->napi);
    adapter->watchdog = spk_timer_add(
        adapter->irq_mode >= 2u ? 2000000ULL : 50000ULL, rtl_watchdog, adapter);
}

static int rtl_request_irq(struct rtl_adapter *adapter)
{
    if (spk_pci_enable_msi(adapter->pci, rtl_intr, adapter, 0, 0) == 0) {
        adapter->irq_mode = 2u;
        return 0;
    }
    if (spk_request_irq(adapter->pci, rtl_intr, adapter) == 0) {
        adapter->irq_mode = 1u;
        return 0;
    }
    return -5;
}

static void rtl_release_irq(struct rtl_adapter *adapter)
{
    if (adapter->irq_mode == 2u)
        spk_pci_disable_msi(adapter->pci);
    else if (adapter->irq_mode == 1u)
        spk_free_irq(adapter->pci);
    adapter->irq_mode = 0u;
}

static void rtl_init_rxcfg(struct rtl_adapter *adapter)
{
    unsigned int rcr;
    if (adapter->is_8125)
        rcr = RTL_RX_FETCH_DFLT_8125 | RTL_RX_DMA_BURST | RTL_RX_PAUSE_SLOT_ON;
    else if (adapter->is_8168h)
        rcr = RTL_RX_128_INT_EN | RTL_RX_MULTI_EN | RTL_RX_DMA_BURST | RTL_RX_EARLY_OFF;
    else if (adapter->is_8168_pcie)
        rcr = RTL_RX_128_INT_EN | RTL_RX_MULTI_EN | RTL_RX_DMA_BURST;
    else
        rcr = RTL_RX_FIFO_THRESH | RTL_RX_DMA_BURST;
    rtl_w32(adapter, RTL_RXCONFIG, rcr);
}

static void rtl_set_rx_mode(struct spk_netdev *netdev)
{
    struct rtl_adapter *adapter = spk_netdev_priv(netdev);
    unsigned int flags = spk_netdev_get_flags(netdev);
    unsigned int rx_mode = RTL_RX_ACCEPT_BROADCAST | RTL_RX_ACCEPT_MULTICAST |
                           RTL_RX_ACCEPT_MY_PHYS;
    unsigned int mar = 0xffffffffu;
    unsigned int rcr;

    if (flags & IFF_PROMISC) {
        rx_mode |= RTL_RX_ACCEPT_ALL_PHYS;
    } else if ((flags & IFF_ALLMULTI) == 0u) {
        mar = 0xffffffffu;
    }
    rtl_w32(adapter, RTL_MAR0, mar);
    rtl_w32(adapter, RTL_MAR4, mar);
    rcr = rtl_r32(adapter, RTL_RXCONFIG);
    rtl_w32(adapter, RTL_RXCONFIG, (rcr & ~RTL_RX_ACCEPT_OK_MASK) | rx_mode);
}

static int rtl_open(struct spk_netdev *netdev)
{
    struct rtl_adapter *adapter = spk_netdev_priv(netdev);
    unsigned short cplus;
    unsigned int txcfg;

    if (adapter->opened)
        return 0;
    if (rtl_alloc_rings(adapter) != 0)
        return -12;
    if (rtl_reset_hw(adapter) != 0) {
        rtl_free_rings(adapter);
        return -5;
    }

    rtl_w8(adapter, RTL_CFG9346, RTL_CFG9346_UNLOCK);

    cplus = rtl_r16(adapter, RTL_CPLUSCMD);
    cplus &= (unsigned short)~(RTL_CPLUS_RX_VLAN | RTL_CPLUS_RX_CSUM);
    if (!adapter->is_8168_pcie && !adapter->is_8125)
        cplus |= RTL_CPLUS_PCI_MULRW;
    rtl_w16(adapter, RTL_CPLUSCMD, cplus);
    rtl_w16(adapter, RTL_INTRMITIGATE, 0u);

    if (adapter->is_8125) {
        rtl_w8(adapter, RTL_INT_CFG0_8125, 0x00u);
        rtl_w32(adapter, RTL_RSS_CTRL_8125, 0x00u);
        rtl_w16(adapter, RTL_Q_NUM_CTRL_8125, 0x00u);
        rtl_w8(adapter, RTL_CONFIG3,
               (unsigned char)(rtl_r8(adapter, RTL_CONFIG3) & ~RTL_CFG3_RDY_TO_L23));
    } else if (adapter->is_8168h) {
        rtl_w8(adapter, RTL_MTPS, RTL_MTPS_EARLY_SIZE);
        rtl_hw_start_8168h_1(adapter);
    } else {
        rtl_w8(adapter, RTL_MTPS,
               adapter->is_8168_pcie ? RTL_MTPS_EARLY_SIZE : RTL_MTPS_TX_PACKET_MAX);
        if (adapter->is_8168_pcie)
            rtl_w32(adapter, RTL_MISC,
                    rtl_r32(adapter, RTL_MISC) & ~RTL_MISC_RXDV_GATED_EN);
    }

    rtl_w16(adapter, RTL_RXMAXSIZE, RTL_RX_MAX_SIZE);

    /* Program descriptor ring DMA base addresses (high before low on 64-bit) */
    rtl_w32(adapter, RTL_THPDS_HI, 0u);
    rtl_w32(adapter, RTL_THPDS_LO, 0u);
    rtl_w32(adapter, RTL_TNPDS_HI, (unsigned int)(adapter->tx_ring_dma >> 32));
    rtl_w32(adapter, RTL_TNPDS_LO, (unsigned int)adapter->tx_ring_dma);
    rtl_w32(adapter, RTL_RDSAR_HI, (unsigned int)(adapter->rx_ring_dma >> 32));
    rtl_w32(adapter, RTL_RDSAR_LO, (unsigned int)adapter->rx_ring_dma);

    rtl_w8(adapter, RTL_CFG9346, RTL_CFG9346_LOCK);
    (void)rtl_r8(adapter, RTL_CMD); /* PCI write commit */

    /* Enable TX/RX engines, then init RxConfig / TxConfig / acceptance mask */
    rtl_w8(adapter, RTL_CMD, RTL_CMD_TX_EN | RTL_CMD_RX_EN);
    rtl_init_rxcfg(adapter);
    txcfg = RTL_TX_DMA_BURST | RTL_TX_IFG_NORMAL;
    if (adapter->is_8168h)
        txcfg |= RTL_TXCFG_AUTO_FIFO;
    rtl_w32(adapter, RTL_TXCONFIG, txcfg);
    rtl_set_rx_mode(netdev);

    (void)rtl_irq_read_ack(adapter);
    adapter->opened = 1u;

    if (rtl_request_irq(adapter) != 0) {
        adapter->opened = 0u;
        rtl_w8(adapter, RTL_CMD, 0u);
        rtl_free_rings(adapter);
        return -5;
    }

    rtl_irq_enable(adapter);
    adapter->carrier = 0u;
    rtl_watchdog(adapter);
    return 0;
}

static int rtl_stop(struct spk_netdev *netdev)
{
    struct rtl_adapter *adapter = spk_netdev_priv(netdev);
    if (!adapter->opened)
        return 0;
    adapter->opened = 0u;
    rtl_irq_mask_all(adapter);
    (void)rtl_irq_read_ack(adapter);
    rtl_w8(adapter, RTL_CMD, 0u);
    rtl_release_irq(adapter);
    if (adapter->watchdog != 0ULL) {
        spk_timer_del(adapter->watchdog);
        adapter->watchdog = 0ULL;
    }
    rtl_free_rings(adapter);
    adapter->carrier = 0u;
    spk_netif_carrier_off(netdev);
    return 0;
}

static int rtl_start_xmit(struct spk_netdev *netdev, struct spk_skb *skb)
{
    struct rtl_adapter *adapter = spk_netdev_priv(netdev);
    unsigned int length = spk_skb_len(skb);
    unsigned int next = adapter->tx_head;
    unsigned int tx_len = length;
    unsigned int eor;
    struct rtl_desc *desc;

    if (!adapter->opened) {
        spk_skb_free(skb);
        return 0;
    }
    if ((next + 1u) % RTL_RING_COUNT == adapter->tx_tail) {
        spk_netif_stop_queue(netdev);
        return 1;
    }
    if (length > RTL_BUF_SIZE) {
        spk_skb_free(skb);
        return 0;
    }
    if (tx_len < RTL_ETH_ZLEN) {
        memset(adapter->tx_buffers + next * RTL_BUF_SIZE, 0, RTL_ETH_ZLEN);
        tx_len = RTL_ETH_ZLEN;
    }
    memcpy(adapter->tx_buffers + next * RTL_BUF_SIZE, spk_skb_data(skb), length);

    desc = &adapter->tx_ring[next];
    eor = (next == RTL_RING_COUNT - 1u) ? RTL_DESC_EOR : 0u;
    desc->addr = adapter->tx_buffers_dma + (unsigned long long)next * RTL_BUF_SIZE;
    desc->opts2 = 0u;
    spk_mb();
    rtl_desc_write_opts1(desc, RTL_DESC_OWN | RTL_DESC_FS | RTL_DESC_LS | eor | tx_len);
    spk_mb();

    adapter->tx_head = (next + 1u) % RTL_RING_COUNT;
    rtl_ring_tx_doorbell(adapter);
    spk_skb_free(skb);
    return 0;
}

static int rtl_set_mac(struct spk_netdev *netdev, const unsigned char *address)
{
    struct rtl_adapter *adapter = spk_netdev_priv(netdev);
    memcpy(adapter->mac, address, 6);
    rtl_write_mac(adapter);
    return 0;
}

static int rtl_change_mtu(struct spk_netdev *netdev, unsigned int mtu)
{
    (void)netdev;
    if (mtu > RTL_ETH_DATA_LEN)
        return -22;
    return 0;
}

static void rtl_tx_timeout(struct spk_netdev *netdev)
{
    struct rtl_adapter *adapter = spk_netdev_priv(netdev);
    adapter->tx_timeouts++;
    spk_napi_schedule(adapter->napi);
}

static const struct spk_net_ops rtl_net_ops = {
    .open = rtl_open,
    .stop = rtl_stop,
    .start_xmit = rtl_start_xmit,
    .set_rx_mode = rtl_set_rx_mode,
    .set_mac_address = rtl_set_mac,
    .change_mtu = rtl_change_mtu,
    .tx_timeout = rtl_tx_timeout,
};

static int rtl_probe(struct spk_pci_device *pci)
{
    static const int bar_order[3] = { 2, 1, 0 };
    struct rtl_adapter *adapter;
    unsigned int slot;
    unsigned int i;
    unsigned long long bar_base = 0ULL;
    unsigned long bar_len = 0UL;
    int dev_id;

    adapter = spk_kzalloc(sizeof(*adapter));
    if (!adapter)
        return -12;
    adapter->pci = pci;

    for (slot = 0; slot < RTL_MAX_ADAPTERS; slot++) {
        if (!rtl_adapters[slot]) {
            rtl_adapters[slot] = adapter;
            break;
        }
    }
    if (slot == RTL_MAX_ADAPTERS)
        goto fail;

    if (spk_pci_enable_device(pci) != 0)
        goto fail;
    spk_pci_set_master(pci);

    dev_id = spk_pci_read_config_word(pci, 0x02);
    adapter->device_id = (dev_id >= 0) ? (unsigned int)dev_id : 0u;
    adapter->is_8125 = (adapter->device_id == 0x8125u ||
                        adapter->device_id == 0x8126u ||
                        adapter->device_id == 0x3000u);

    for (i = 0; i < 3; i++) {
        bar_base = spk_pci_resource_start(pci, bar_order[i]);
        if (bar_base != 0ULL) {
            bar_len = spk_pci_resource_len(pci, bar_order[i]);
            break;
        }
    }
    if (bar_base == 0ULL)
        goto fail;
    if (bar_len < 0x1000UL)
        bar_len = adapter->is_8125 ? 0x4000UL : 0x1000UL;
    adapter->mmio_len = bar_len;

    adapter->mmio = spk_ioremap(bar_base, adapter->mmio_len);
    if (!adapter->mmio)
        goto fail;

    if (rtl_reset_hw(adapter) != 0) {
        spk_pr_err(RTL_DRIVER_NAME ": hardware reset timeout\n");
        goto fail;
    }
    adapter->xid = (rtl_r32(adapter, RTL_TXCONFIG) >> 20) & 0xfcfu;
    adapter->is_8168h = (adapter->xid == 0x541u || adapter->xid == 0x6c0u);
    adapter->is_8168_pcie = (adapter->device_id == 0x8168u ||
                             adapter->device_id == 0x8161u ||
                             adapter->device_id == 0x8162u ||
                             adapter->device_id == 0x8136u);
    rtl_read_mac(adapter, slot);

    adapter->netdev =
        spk_netdev_alloc("eth%d", adapter->mac, 6u, adapter, &rtl_net_ops);
    if (!adapter->netdev)
        goto fail;
    adapter->napi = spk_napi_add(adapter->netdev, rtl_poll, 64);
    if (!adapter->napi)
        goto fail;
    if (spk_netdev_register(adapter->netdev) != 0)
        goto fail;

    spk_printk(RTL_DRIVER_NAME ": attached Realtek 0x%04x xid 0x%03x%s MAC %02x:%02x:%02x:%02x:%02x:%02x\n",
               adapter->device_id, adapter->xid,
               adapter->is_8168h ? " (8168H)" : (adapter->is_8125 ? " (8125)" : ""),
               adapter->mac[0], adapter->mac[1],
               adapter->mac[2], adapter->mac[3], adapter->mac[4],
               adapter->mac[5]);
    return 0;

fail:
    if (slot < RTL_MAX_ADAPTERS)
        rtl_adapters[slot] = 0;
    if (adapter->napi && adapter->netdev)
        spk_napi_del(adapter->netdev, adapter->napi);
    if (adapter->netdev)
        spk_netdev_free(adapter->netdev);
    if (adapter->mmio)
        spk_iounmap(adapter->mmio, adapter->mmio_len);
    spk_kfree(adapter);
    return -5;
}

static void rtl_remove(struct spk_pci_device *pci)
{
    unsigned int slot;
    for (slot = 0; slot < RTL_MAX_ADAPTERS; slot++) {
        struct rtl_adapter *adapter = rtl_adapters[slot];
        if (!adapter || adapter->pci != pci)
            continue;
        rtl_adapters[slot] = 0;
        if (adapter->netdev) {
            if (adapter->opened)
                rtl_stop(adapter->netdev);
            spk_netdev_unregister(adapter->netdev);
            if (adapter->napi)
                spk_napi_del(adapter->netdev, adapter->napi);
            spk_netdev_free(adapter->netdev);
        } else {
            rtl_free_rings(adapter);
        }
        if (adapter->mmio)
            spk_iounmap(adapter->mmio, adapter->mmio_len);
        spk_kfree(adapter);
        return;
    }
}

static const struct spk_pci_device_id r8169_ids[] = {
    { 0x10ecu, 0x8169u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* RTL8169 */
    { 0x10ecu, 0x8168u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* RTL8168/8111 */
    { 0x10ecu, 0x8167u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* RTL8169SC */
    { 0x10ecu, 0x8136u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* RTL8101E/8106E */
    { 0x10ecu, 0x8161u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* RTL8168/8111 */
    { 0x10ecu, 0x8162u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* RTL8162 */
    { 0x10ecu, 0x8125u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 1 }, /* RTL8125 2.5G */
    { 0x10ecu, 0x8126u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 1 }, /* RTL8126 5G */
    { 0x10ecu, 0x3000u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 1 }, /* Killer E3000 */
    { 0x1186u, 0x4300u, SPK_PCI_ANY_ID, SPK_PCI_ANY_ID, 0, 0, 0 }, /* D-Link DGE-528T */
    { 0, 0, 0, 0, 0, 0, 0 },
};

static const struct spk_pci_driver r8169_pci_driver = {
    .name = RTL_DRIVER_NAME,
    .id_table = r8169_ids,
    .probe = rtl_probe,
    .remove = rtl_remove,
};

static int r8169_init(void)
{
    int result = spk_pci_driver_register(&r8169_pci_driver);
    if (result != 0)
        spk_pr_err(RTL_DRIVER_NAME ": PCI driver registration failed\n");
    return result;
}

static void r8169_exit(void)
{
    spk_pci_driver_unregister(&r8169_pci_driver);
}

SPK_MODULE("r8169", "1.0", "GPL", r8169_init, r8169_exit);
