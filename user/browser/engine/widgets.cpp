#include "widgets.hpp"
#include "container.hpp"
#include "dom_bridge.hpp"
#include "page_internal.hpp"
#include <algorithm>
#include <cctype>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <sstream>

namespace space {

using litehtml::operator""_px;

namespace {

size_t prev_utf8_boundary(const std::string& s, size_t idx) {
    if (idx == 0 || s.empty()) return 0;
    size_t i = std::min(idx, s.size());
    do {
        --i;
    } while (i > 0 && (static_cast<unsigned char>(s[i]) & 0xC0) == 0x80);
    return i;
}

size_t next_utf8_boundary(const std::string& s, size_t idx) {
    if (idx >= s.size()) return s.size();
    size_t i = idx + 1;
    while (i < s.size() && (static_cast<unsigned char>(s[i]) & 0xC0) == 0x80) {
        ++i;
    }
    return i;
}

litehtml::uint_ptr pick_font(const litehtml::element* el, SpacePage* page, int& out_h) {
    litehtml::uint_ptr fh = el->css().get_font();
    out_h = static_cast<int>(el->css().get_font_metrics().height.value());
    if (fh == 0 && page) {
        page->ensure_ui_font();
        fh = page->ui_font;
        if (out_h <= 0) out_h = 18;
    }
    if (out_h <= 0) out_h = 16;
    return fh;
}

void draw_box_border_uniform(const SpaceHostCallbacks& cb, int x, int y, int w, int h,
                             uint32_t col, int width = 1, int radius = 0) {
    if (!cb.draw_borders || w <= 0 || h <= 0) return;
    SpaceBorders b{};
    b.x = x;
    b.y = y;
    b.w = w;
    b.h = h;
    b.left = {width, col, SPACE_BORDER_SOLID};
    b.top = {width, col, SPACE_BORDER_SOLID};
    b.right = {width, col, SPACE_BORDER_SOLID};
    b.bottom = {width, col, SPACE_BORDER_SOLID};
    b.radius_tl_x = b.radius_tl_y = radius;
    b.radius_tr_x = b.radius_tr_y = radius;
    b.radius_br_x = b.radius_br_y = radius;
    b.radius_bl_x = b.radius_bl_y = radius;
    cb.draw_borders(cb.user_data, &b);
}

void draw_win98_bevel(const SpaceHostCallbacks& cb, int x, int y, int w, int h, bool sunken) {
    if (!cb.draw_borders || w < 4 || h < 4) return;
    uint32_t outer_tl = sunken ? 0xff808080u : 0xffffffffu;
    uint32_t outer_br = sunken ? 0xffffffffu : 0xff404040u;
    uint32_t inner_tl = sunken ? 0xff404040u : 0xffdfdfdfu;
    uint32_t inner_br = sunken ? 0xffdfdfdfu : 0xff808080u;
    SpaceBorders b{};
    b.x = x;
    b.y = y;
    b.w = w;
    b.h = h;
    b.left = {1, outer_tl, SPACE_BORDER_SOLID};
    b.top = {1, outer_tl, SPACE_BORDER_SOLID};
    b.right = {1, outer_br, SPACE_BORDER_SOLID};
    b.bottom = {1, outer_br, SPACE_BORDER_SOLID};
    cb.draw_borders(cb.user_data, &b);

    SpaceBorders b2{};
    b2.x = x + 1;
    b2.y = y + 1;
    b2.w = w - 2;
    b2.h = h - 2;
    b2.left = {1, inner_tl, SPACE_BORDER_SOLID};
    b2.top = {1, inner_tl, SPACE_BORDER_SOLID};
    b2.right = {1, inner_br, SPACE_BORDER_SOLID};
    b2.bottom = {1, inner_br, SPACE_BORDER_SOLID};
    cb.draw_borders(cb.user_data, &b2);
}

void draw_aero_gloss_box(const SpaceHostCallbacks& cb, int x, int y, int w, int h, int rad,
                         uint32_t c0, uint32_t c1, uint32_t c2, uint32_t c3,
                         uint32_t border, uint32_t inner_rim) {
    if (w <= 0 || h <= 0) return;
    int radii[8] = {rad, rad, rad, rad, rad, rad, rad, rad};
    if (cb.draw_linear_gradient) {
        uint32_t colors[4] = {c0, c1, c2, c3};
        float stops[4] = {0.0f, 0.48f, 0.50f, 1.0f};
        cb.draw_linear_gradient(cb.user_data, x, y, w, h,
                                static_cast<float>(x), static_cast<float>(y),
                                static_cast<float>(x), static_cast<float>(y + h),
                                colors, stops, 4, rad > 0 ? radii : nullptr);
    } else if (cb.fill_rect) {
        cb.fill_rect(cb.user_data, x, y, w, h, c2, rad > 0 ? radii : nullptr);
    }
    if (w > 2 && h > 2) {
        draw_box_border_uniform(cb, x + 1, y + 1, w - 2, h - 2, inner_rim, 1, std::max(0, rad - 1));
    }
    draw_box_border_uniform(cb, x, y, w, h, border, 1, rad);
}

bool is_focused_el(const SpacePage* page, const litehtml::element* self) {
    if (!page || !page->page_focused) return false;
    auto f = page->focused_el.lock();
    return f && f.get() == self;
}

bool is_active_el(const SpacePage* page, const litehtml::element* self) {
    if (!page) return false;
    auto a = page->active_el.lock();
    return a && a.get() == self;
}

} // namespace

void el_script::parse_attributes() {
    html_tag::parse_attributes();
}

void el_script::compute_styles(bool recursive) {
    html_tag::compute_styles(recursive);
    css().set_display(litehtml::display_none);
}

// =========================================================================
// <input>
// =========================================================================

el_space_input::el_space_input(const std::shared_ptr<litehtml::document>& doc, SpacePage* page)
    : litehtml::html_tag(doc), page_(page) {}

std::string el_space_input::input_type() const {
    const char* t = get_attr("type");
    if (!t || !*t) return "text";
    return to_lower_ascii(t);
}

bool el_space_input::is_hidden() const {
    return input_type() == "hidden";
}

bool el_space_input::is_checkable() const {
    std::string t = input_type();
    return t == "checkbox" || t == "radio";
}

bool el_space_input::is_button_like() const {
    std::string t = input_type();
    return t == "submit" || t == "button" || t == "reset";
}

bool el_space_input::is_text_like() const {
    return !is_hidden() && !is_checkable() && !is_button_like() && input_type() != "range";
}

bool el_space_input::is_replaced() const {
    return !is_hidden();
}

void el_space_input::parse_attributes() {
    if (!value_dirty_) {
        const char* val = get_attr("value");
        value_ = val ? val : "";
        if (input_type() == "range" && value_.empty()) value_ = "50";
        caret_ = value_.size();
    }
    if (!checked_dirty_) {
        checked_ = (get_attr("checked") != nullptr);
    }
    html_tag::parse_attributes();
}

void el_space_input::compute_styles(bool recursive) {
    html_tag::compute_styles(recursive);
    if (is_hidden()) {
        css().set_display(litehtml::display_none);
    }
}

void el_space_input::set_current_value(const std::string& v, bool mark_dirty_flag) {
    value_ = v;
    value_dirty_ = true;
    caret_ = std::min(caret_, value_.size());
    if (mark_dirty_flag && page_) {
        page_->mark_dirty(is_button_like(), true);
    }
}

void el_space_input::uncheck_radio_siblings() {
    const char* my_name = get_attr("name");
    if (!my_name || !*my_name) return;
    auto doc = get_document();
    if (!doc) return;
    auto root = doc->root();
    if (!root) return;
    std::vector<litehtml::element::ptr> stack = {root};
    while (!stack.empty()) {
        auto cur = stack.back();
        stack.pop_back();
        if (cur.get() != this && cur->get_tagName() && std::strcmp(cur->get_tagName(), "input") == 0) {
            if (auto* other = dynamic_cast<el_space_input*>(cur.get())) {
                if (other->input_type() == "radio") {
                    const char* oname = other->get_attr("name");
                    if (oname && std::strcmp(oname, my_name) == 0) {
                        other->set_checked(false, false);
                    }
                }
            }
        }
        for (const auto& ch : cur->children()) {
            stack.push_back(ch);
        }
    }
}

void el_space_input::set_checked(bool c, bool handle_radio_group) {
    if (handle_radio_group && c && input_type() == "radio") {
        uncheck_radio_siblings();
    }
    checked_ = c;
    checked_dirty_ = true;
    set_pseudo_class(litehtml::_checked_, c);
    if (page_) page_->mark_dirty(false, true);
}

void el_space_input::select_all() {
    caret_ = value_.size();
    all_selected_ = !value_.empty();
    if (page_) page_->mark_dirty(false, true);
}

bool el_space_input::check_validity(std::string* out_message) const {
    if (get_attr("disabled")) {
        if (out_message) out_message->clear();
        return true;
    }
    std::string t = input_type();
    if (get_attr("required") != nullptr) {
        if (is_checkable()) {
            if (!checked_) {
                if (out_message) *out_message = "Please check this box if you want to proceed.";
                return false;
            }
        } else if (trim_ascii(value_).empty()) {
            if (out_message) *out_message = "Please fill out this field.";
            return false;
        }
    }
    if (!value_.empty()) {
        if (t == "email") {
            size_t at = value_.find('@');
            if (at == std::string::npos || at == 0 || at + 1 >= value_.size() ||
                value_.find('.', at) == std::string::npos) {
                if (out_message) *out_message = "Please enter a valid email address.";
                return false;
            }
        }
        if (const char* ml = get_attr("minlength")) {
            int minl = std::atoi(ml);
            if (minl > 0 && static_cast<int>(value_.size()) < minl) {
                if (out_message) *out_message = "Please lengthen this text.";
                return false;
            }
        }
        if (const char* xl = get_attr("maxlength")) {
            int maxl = std::atoi(xl);
            if (maxl > 0 && static_cast<int>(value_.size()) > maxl) {
                if (out_message) *out_message = "Please shorten this text.";
                return false;
            }
        }
    }
    if (out_message) out_message->clear();
    return true;
}

std::string el_space_input::display_text() const {
    std::string t = input_type();
    if (t == "password") {
        return std::string(value_.size(), '*');
    }
    if (t == "submit") {
        return value_.empty() ? "Submit" : value_;
    }
    if (t == "reset") {
        return value_.empty() ? "Reset" : value_;
    }
    return value_;
}

void el_space_input::get_content_size(litehtml::size& sz, litehtml::pixel_t /*max_width*/) {
    std::string t = input_type();
    if (is_hidden()) {
        sz.width = 0_px;
        sz.height = 0_px;
        return;
    }
    if (is_checkable()) {
        sz.width = 16_px;
        sz.height = 16_px;
        return;
    }
    if (t == "range") {
        sz.width = 140_px;
        sz.height = 22_px;
        return;
    }
    int fh_px = 18;
    litehtml::uint_ptr fh = pick_font(this, page_, fh_px);
    if (is_button_like()) {
        std::string txt = display_text();
        int tw = (page_ && page_->cb.text_width)
                     ? page_->cb.text_width(page_->cb.user_data, txt.c_str(), fh)
                     : static_cast<int>(txt.size() * 8);
        sz.width = static_cast<float>(std::max(54, tw + 18));
        sz.height = static_cast<float>(std::max(24, fh_px + 8));
        return;
    }
    int cols = 20;
    if (const char* sz_attr = get_attr("size")) {
        int parsed = std::atoi(sz_attr);
        if (parsed > 0 && parsed < 200) cols = parsed;
    }
    sz.width = static_cast<float>(std::max(60, cols * 8));
    sz.height = static_cast<float>(std::max(22, fh_px + 6));
}

void el_space_input::draw(litehtml::uint_ptr hdc, litehtml::pixel_t x, litehtml::pixel_t y,
                          const litehtml::position* clip,
                          const std::shared_ptr<litehtml::render_item>& ri) {
    if (is_hidden()) return;
    html_tag::draw(hdc, x, y, clip, ri);
    if (!page_) return;

    litehtml::position pos = ri->pos();
    pos.x += x;
    pos.y += y;
    int px = static_cast<int>(std::round(pos.x.value()));
    int py = static_cast<int>(std::round(pos.y.value()));
    int pw = static_cast<int>(std::round(pos.width.value()));
    int ph = static_cast<int>(std::round(pos.height.value()));
    if (pw <= 0 || ph <= 0) return;

    const auto& cb = page_->cb;
    const bool focused = is_focused_el(page_, this);
    const bool active = is_active_el(page_, this);
    const bool dark = page_->dark_mode;
    const bool win98 = page_->is_win98;
    const bool vortex = page_->is_vortex;
    const bool use_pal = page_->has_palette && !win98 && !vortex;
    const SpaceThemePalette& pal = page_->palette;
    const int inp_rad = win98 ? 0 : (use_pal ? std::clamp(static_cast<int>(pal.input_radius), 0, 10) : (vortex ? 4 : 5));
    const int btn_rad = win98 ? 0 : (use_pal ? std::clamp(static_cast<int>(pal.button_radius), 0, 12) : (vortex ? 4 : 5));
    int radii[8] = {inp_rad, inp_rad, inp_rad, inp_rad, inp_rad, inp_rad, inp_rad, inp_rad};
    int btn_radii[8] = {btn_rad, btn_rad, btn_rad, btn_rad, btn_rad, btn_rad, btn_rad, btn_rad};
    std::string t = input_type();

    int fh_px = 16;
    litehtml::uint_ptr fh = pick_font(this, page_, fh_px);

    if (t == "checkbox") {
        uint32_t accent = use_pal ? pal.accent : 0xff2563ebu;
        uint32_t bg = win98 ? 0xffffffffu
                            : (checked_ ? accent : (use_pal ? pal.input_bg : (dark ? 0xff242834u : 0xffffffffu)));
        int box_sz = std::min(pw, ph);
        int bx = px + (pw - box_sz) / 2;
        int by = py + (ph - box_sz) / 2;
        int cr = win98 ? 0 : std::clamp(inp_rad, 2, 4);
        int r3[8] = {cr, cr, cr, cr, cr, cr, cr, cr};
        if (vortex) {
            if (checked_) {
                draw_aero_gloss_box(cb, bx, by, box_sz, box_sz, 3,
                                    0xff9ad3fbu, 0xff4fa4eau, 0xff1e75c9u, 0xff3690deu,
                                    0xff2c628bu, 0x80ffffffu);
            } else {
                draw_aero_gloss_box(cb, bx, by, box_sz, box_sz, 3,
                                    dark ? 0xff283446u : 0xffffffffu,
                                    dark ? 0xff202b3bu : 0xfff2f6fbu,
                                    dark ? 0xff18212fu : 0xffe4ecf5u,
                                    dark ? 0xff1e2938u : 0xffeef4fbu,
                                    focused ? (dark ? 0xff52a6ebu : 0xff3c7fb1u) : (dark ? 0xff566b87u : 0xff708299u),
                                    dark ? 0x30ffffffu : 0xd8ffffffu);
            }
        } else {
            if (cb.fill_rect) cb.fill_rect(cb.user_data, bx, by, box_sz, box_sz, bg, win98 ? nullptr : r3);
            if (win98) {
                draw_win98_bevel(cb, bx, by, box_sz, box_sz, true);
            } else {
                uint32_t bcol = use_pal
                    ? (focused ? pal.input_focus_border : (checked_ ? accent : pal.input_border))
                    : (focused ? 0xff3b82f6u : (checked_ ? 0xff2563ebu : (dark ? 0xff4b5563u : 0xff94a3b8u)));
                draw_box_border_uniform(cb, bx, by, box_sz, box_sz, bcol, 1, cr);
            }
        }
        if (checked_ && cb.fill_rect) {
            uint32_t tick_col = win98 ? 0xff000000u : (use_pal ? pal.selection_text : 0xffffffffu);
            int pad = std::max(3, box_sz / 4);
            cb.fill_rect(cb.user_data, bx + pad, by + pad, box_sz - 2 * pad, box_sz - 2 * pad, tick_col, nullptr);
        }
        return;
    }

    if (t == "radio") {
        int d = std::min(pw, ph);
        int bx = px + (pw - d) / 2;
        int by = py + (ph - d) / 2;
        int hr = d / 2;
        int rrad[8] = {hr, hr, hr, hr, hr, hr, hr, hr};
        uint32_t bg = win98 ? 0xffffffffu
                            : (vortex ? (dark ? 0xff1e2838u : 0xfff8fbffu)
                                      : (use_pal ? pal.input_bg : (dark ? 0xff242834u : 0xffffffffu)));
        if (cb.fill_rect) cb.fill_rect(cb.user_data, bx, by, d, d, bg, rrad);
        uint32_t bcol = vortex
            ? (focused ? 0xff3c7fb1u : (checked_ ? 0xff2a7ac4u : (dark ? 0xff5a6f8cu : 0xff6e849eu)))
            : (use_pal
                ? (focused ? pal.input_focus_border : (checked_ ? pal.accent : pal.input_border))
                : (focused ? 0xff3b82f6u : (checked_ ? 0xff2563ebu : (dark ? 0xff6b7280u : 0xff64748bu))));
        draw_box_border_uniform(cb, bx, by, d, d, bcol, win98 ? 1 : (vortex ? 1 : 2), hr);
        if (checked_ && cb.fill_rect) {
            int pad = std::max(4, d / 3);
            int inner = std::max(4, d - 2 * pad);
            int ir = inner / 2;
            int irad[8] = {ir, ir, ir, ir, ir, ir, ir, ir};
            cb.fill_rect(cb.user_data, bx + (d - inner) / 2, by + (d - inner) / 2, inner, inner,
                         win98 ? 0xff000000u : (vortex ? 0xff2582d6u : (use_pal ? pal.accent : 0xff2563ebu)), irad);
        }
        return;
    }

    if (t == "range") {
        double minv = get_attr("min") ? std::atof(get_attr("min")) : 0.0;
        double maxv = get_attr("max") ? std::atof(get_attr("max")) : 100.0;
        if (maxv <= minv) maxv = minv + 1.0;
        double cur = value_.empty() ? 50.0 : std::atof(value_.c_str());
        double ratio = std::clamp((cur - minv) / (maxv - minv), 0.0, 1.0);
        int track_y = py + ph / 2 - 2;
        int track_r[8] = {2, 2, 2, 2, 2, 2, 2, 2};
        if (cb.fill_rect) {
            uint32_t tr_bg = vortex ? (dark ? 0xff1d2838u : 0xffd2dfeeu)
                                    : (use_pal ? pal.track_bg : (dark ? 0xff374151u : 0xffcbd5e1u));
            uint32_t tr_fill = win98 ? 0xff000080u : (vortex ? 0xff2c8ce0u : (use_pal ? pal.accent : 0xff2563ebu));
            cb.fill_rect(cb.user_data, px + 4, track_y, pw - 8, 4, tr_bg, win98 ? nullptr : track_r);
            cb.fill_rect(cb.user_data, px + 4, track_y, static_cast<int>((pw - 8) * ratio), 4,
                         tr_fill, win98 ? nullptr : track_r);
            int kw = 12, kh = 16;
            int kx = px + 4 + static_cast<int>((pw - 16) * ratio) - kw / 2 + 4;
            int ky = py + (ph - kh) / 2;
            int kr[8] = {6, 6, 6, 6, 6, 6, 6, 6};
            if (vortex) {
                draw_aero_gloss_box(cb, kx, ky, kw, kh, 4,
                                    dark ? 0xff3a4d66u : 0xffffffffu,
                                    dark ? 0xff2b3c52u : 0xffeef5fcu,
                                    dark ? 0xff1d2b3eu : 0xffcfe0f3u,
                                    dark ? 0xff25354au : 0xffe1ecfau,
                                    focused ? 0xff3c7fb1u : (dark ? 0xff5a7494u : 0xff6e849eu),
                                    dark ? 0x40ffffffu : 0xd8ffffffu);
            } else {
                uint32_t th_bg = win98 ? 0xffc0c0c0u : (use_pal ? pal.button_bg : 0xffffffffu);
                uint32_t th_brd = use_pal ? (focused ? pal.input_focus_border : pal.accent) : 0xff2563ebu;
                cb.fill_rect(cb.user_data, kx, ky, kw, kh, th_bg, win98 ? nullptr : kr);
                if (win98) draw_win98_bevel(cb, kx, ky, kw, kh, false);
                else draw_box_border_uniform(cb, kx, ky, kw, kh, th_brd, 1, 6);
            }
        }
        return;
    }

    if (is_button_like()) {
        uint32_t bg = web_color_to_argb(css().get_bg().m_color);
        if (vortex && (bg >> 24) == 0) {
            if (active) {
                draw_aero_gloss_box(cb, px, py, pw, ph, btn_rad,
                                    dark ? 0xff1d3d61u : 0xffe5f4fcu,
                                    dark ? 0xff183554u : 0xffc4e5f6u,
                                    dark ? 0xff112842u : 0xff98d1efu,
                                    dark ? 0xff163150u : 0xffaddcf6u,
                                    0xff2c628bu, dark ? 0x35ffffffu : 0xd0ffffffu);
            } else if (dark) {
                draw_aero_gloss_box(cb, px, py, pw, ph, btn_rad,
                                    0xff324156u, 0xff263346u, 0xff1a2433u, 0xff222e40u,
                                    focused ? 0xff4da6e8u : 0xff4a5d75u, 0x30ffffffu);
            } else {
                draw_aero_gloss_box(cb, px, py, pw, ph, btn_rad,
                                    0xfffefeffu, 0xffeff3f8u, 0xffdbe3eeu, 0xffeaedf5u,
                                    focused ? 0xff3c7fb1u : 0xff707070u, 0xd8ffffffu);
            }
        } else {
            if ((bg >> 24) == 0) {
                bg = win98 ? 0xffc0c0c0u
                           : (use_pal ? (active ? pal.button_bg_active : pal.button_bg)
                                      : (active ? 0xff1d4ed8u : (dark ? 0xff374151u : 0xffe2e8f0u)));
            }
            if (cb.fill_rect) cb.fill_rect(cb.user_data, px, py, pw, ph, bg, win98 ? nullptr : btn_radii);
            if (win98) {
                draw_win98_bevel(cb, px, py, pw, ph, active);
            } else if (!css().get_borders().is_visible()) {
                uint32_t bcol = use_pal
                    ? (focused ? pal.input_focus_border : pal.button_border)
                    : (focused ? 0xff3b82f6u : (dark ? 0xff4b5563u : 0xff94a3b8u));
                draw_box_border_uniform(cb, px, py, pw, ph, bcol, 1, btn_rad);
            }
        }
        std::string label = display_text();
        uint32_t fg = web_color_to_argb(css().get_color());
        if ((fg >> 24) == 0 || (win98 && fg == 0xff000000u) || use_pal) {
            if (use_pal && (fg >> 24) == 0) fg = pal.button_text;
            else if ((fg >> 24) == 0 || (win98 && fg == 0xff000000u))
                fg = win98 ? 0xff000000u : (dark ? 0xfff8fafcu : 0xff0f172au);
        }
        int tw = cb.text_width ? cb.text_width(cb.user_data, label.c_str(), fh) : static_cast<int>(label.size() * 8);
        int tx = px + std::max(4, (pw - tw) / 2) + ((win98 || vortex || use_pal) && active ? 1 : 0);
        int ty = py + std::max(2, (ph - fh_px) / 2) + ((win98 || vortex || use_pal) && active ? 1 : 0);
        if (cb.draw_text && !label.empty()) {
            cb.draw_text(cb.user_data, label.c_str(), fh, fg, tx, ty, pw - 8, ph - 4, 0);
        }
        return;
    }

    // Text-like inputs
    const bool has_author_bg = (web_color_to_argb(css().get_bg().m_color) >> 24) != 0 ||
                               !css().get_bg().m_image.empty();
    const bool has_author_border = css().get_borders().is_visible();
    const int css_rad = static_cast<int>(std::round(css().get_borders().radius.top_left_x.val()));
    const int eff_rad = css_rad > 0 ? css_rad : inp_rad;
    int eff_radii[8] = {eff_rad, eff_rad, eff_rad, eff_rad, eff_rad, eff_rad, eff_rad, eff_rad};
    if (!has_author_bg) {
        uint32_t bg = win98 ? 0xffffffffu
                            : (vortex ? (dark ? 0xff16202eu : 0xffffffffu)
                                      : (use_pal ? pal.input_bg : (dark ? 0xff1e2430u : 0xffffffffu)));
        if (cb.fill_rect) cb.fill_rect(cb.user_data, px, py, pw, ph, bg, win98 ? nullptr : eff_radii);
    }
    if (!has_author_border) {
        if (win98) {
            draw_win98_bevel(cb, px, py, pw, ph, true);
        } else if (vortex) {
            uint32_t bcol = focused ? (dark ? 0xff52a6ebu : 0xff3d7badu) : (dark ? 0xff465a73u : 0xffabadb3u);
            draw_box_border_uniform(cb, px, py, pw, ph, bcol, focused ? 2 : 1, eff_rad);
            if (cb.fill_rect && pw > 4) {
                cb.fill_rect(cb.user_data, px + 2, py + 1, pw - 4, 1, dark ? 0x20000000u : 0x18000000u, nullptr);
            }
        } else {
            uint32_t bcol = use_pal
                ? (focused ? pal.input_focus_border : pal.input_border)
                : (focused ? 0xff3b82f6u : (dark ? 0xff475569u : 0xffcbd5e1u));
            draw_box_border_uniform(cb, px, py, pw, ph, bcol, focused ? 2 : 1, eff_rad);
        }
    }

    const bool is_pw = (input_type() == "password");
    auto repeat_bullets = [](size_t count) -> std::string {
        std::string out;
        out.reserve(count * 3);
        for (size_t i = 0; i < count; ++i) out += "\xE2\x80\xA2";
        return out;
    };
    auto count_utf8_chars = [](const std::string& s, size_t byte_limit) -> size_t {
        size_t n = 0;
        size_t lim = std::min(byte_limit, s.size());
        for (size_t i = 0; i < lim; ++i) {
            if ((static_cast<unsigned char>(s[i]) & 0xC0u) != 0x80u) ++n;
        }
        return n;
    };
    std::string base_disp = is_pw ? repeat_bullets(count_utf8_chars(value_, value_.size())) : display_text();
    const bool active_ime =
        focused && page_ && !page_->ime_preedit.empty() && !is_pw;
    const size_t safe_caret = std::min(caret_, value_.size());
    std::string disp;
    if (active_ime) {
        size_t disp_caret = std::min(caret_, base_disp.size());
        disp = base_disp.substr(0, disp_caret) + page_->ime_preedit + base_disp.substr(disp_caret);
    } else {
        disp = base_disp;
    }
    const char* ph_attr = get_attr("placeholder");
    bool showing_placeholder = disp.empty() && ph_attr && *ph_attr;
    if (showing_placeholder) disp = ph_attr;

    uint32_t fg = web_color_to_argb(css().get_color());
    if (showing_placeholder) fg = use_pal ? pal.text_muted : (dark ? 0xff64748bu : 0xff94a3b8u);
    else if ((fg >> 24) == 0) fg = win98 ? 0xff000000u : (use_pal ? pal.input_text : (dark ? 0xfff1f5f9u : 0xff0f172au));

    int pad_x = ri->padding_left() > 0_px ? 0 : 6;
    int pad_r = ri->padding_right() > 0_px ? 0 : 6;
    int inner_w = std::max(1, pw - pad_x - pad_r);
    std::string before_caret = is_pw ? repeat_bullets(count_utf8_chars(value_, safe_caret))
                                     : base_disp.substr(0, std::min(safe_caret, base_disp.size()));
    int before_px = cb.text_width ? cb.text_width(cb.user_data, before_caret.c_str(), fh)
                                  : static_cast<int>(before_caret.size() * 8);
    int pre_px = 0;
    if (active_ime) {
        pre_px = cb.text_width ? cb.text_width(cb.user_data, page_->ime_preedit.c_str(), fh)
                               : static_cast<int>(page_->ime_preedit.size() * 8);
    }
    int caret_px = before_px + pre_px;
    int scroll_text_x = 0;
    if (caret_px > inner_w - 4) {
        scroll_text_x = caret_px - (inner_w - 4);
    }

    int clip_inset_x = ri->padding_left() > 0_px ? 0 : 3;
    int clip_inset_y = ri->padding_top() > 0_px ? 0 : 2;
    if (cb.set_clip) {
        cb.set_clip(cb.user_data, px + clip_inset_x, py + clip_inset_y,
                    std::max(1, pw - clip_inset_x * 2), std::max(1, ph - clip_inset_y * 2), nullptr);
    }
    int ty = py + std::max(0, (ph - fh_px) / 2);
    if (active_ime && cb.fill_rect && pre_px > 0) {
        int pre_draw_x = px + pad_x + before_px - scroll_text_x;
        cb.fill_rect(cb.user_data, pre_draw_x, py + 3, pre_px + 2, std::max(8, ph - 6), 0x263b82f6u, nullptr);
    }
    if (cb.draw_text && !disp.empty()) {
        cb.draw_text(cb.user_data, disp.c_str(), fh, fg, px + pad_x - scroll_text_x, ty,
                     inner_w + scroll_text_x, ph - 4, 0);
    }
    if (active_ime && cb.fill_rect && pre_px > 0) {
        int pre_draw_x = px + pad_x + before_px - scroll_text_x;
        cb.fill_rect(cb.user_data, pre_draw_x, ty + fh_px + 1, pre_px, 2,
                     win98 ? 0xff000080u : (use_pal ? pal.accent : 0xff3b82f6u), nullptr);
    }
    if (focused && page_ && input_type() != "password") {
        page_->ime_caret_x = px + pad_x + caret_px - scroll_text_x;
        page_->ime_caret_y = py + 2;
        page_->ime_caret_h = std::max(14, ph - 4);
    }
    if (focused && cb.fill_rect) {
        bool blink_on = active_ime || (static_cast<int>(page_->now_ms / 500.0) % 2) == 0;
        if (blink_on) {
            int cx = px + pad_x + caret_px - scroll_text_x;
            cb.fill_rect(cb.user_data, cx, py + 4, 1, std::max(8, ph - 8),
                         win98 ? 0xff000000u : (use_pal ? pal.input_text : (dark ? 0xfff8fafcu : 0xff0f172au)), nullptr);
        }
    }
    if (cb.del_clip) cb.del_clip(cb.user_data);
}

void el_space_input::on_mouse_click(int rel_x, int /*rel_y*/) {
    if (get_attr("disabled")) return;
    std::string t = input_type();
    if (t == "checkbox") {
        set_checked(!checked_, false);
        if (page_ && page_->dom) {
            auto self = shared_from_this();
            page_->dom->dispatch_ui_event(self, "input", true, true);
            page_->dom->dispatch_ui_event(self, "change", true, true);
        }
        return;
    }
    if (t == "radio") {
        if (!checked_) {
            set_checked(true, true);
            if (page_ && page_->dom) {
                auto self = shared_from_this();
                page_->dom->dispatch_ui_event(self, "input", true, true);
                page_->dom->dispatch_ui_event(self, "change", true, true);
            }
        }
        return;
    }
    if (t == "range") {
        auto placement = get_placement();
        int w = std::max(1, static_cast<int>(placement.width.value()));
        double ratio = std::clamp(static_cast<double>(rel_x - 4) / std::max(1, w - 8), 0.0, 1.0);
        double minv = get_attr("min") ? std::atof(get_attr("min")) : 0.0;
        double maxv = get_attr("max") ? std::atof(get_attr("max")) : 100.0;
        double nv = minv + ratio * (maxv - minv);
        char buf[64];
        std::snprintf(buf, sizeof(buf), "%g", std::round(nv));
        set_current_value(buf, true);
        if (page_ && page_->dom) {
            auto self = shared_from_this();
            page_->dom->dispatch_ui_event(self, "input", true, true);
            page_->dom->dispatch_ui_event(self, "change", true, true);
        }
        return;
    }
    if (t == "submit") {
        if (page_) page_->submit_form_for(shared_from_this());
        return;
    }
    if (t == "reset") {
        // Walk up to form and clear controls
        auto p = parent();
        while (p && (!p->get_tagName() || std::strcmp(p->get_tagName(), "form") != 0)) {
            p = p->parent();
        }
        if (p) {
            std::vector<litehtml::element::ptr> stk = {p};
            while (!stk.empty()) {
                auto cur = stk.back();
                stk.pop_back();
                if (auto* inp = dynamic_cast<el_space_input*>(cur.get())) {
                    inp->value_dirty_ = false;
                    inp->checked_dirty_ = false;
                    inp->parse_attributes();
                } else if (auto* ta = dynamic_cast<el_space_textarea*>(cur.get())) {
                    ta->set_current_value("");
                }
                for (const auto& ch : cur->children()) stk.push_back(ch);
            }
            if (page_) page_->mark_dirty(false, true);
        }
        return;
    }
    if (t == "button") return;

    // Text-like: position caret roughly
    if (page_ && page_->cb.text_width) {
        int fh_px = 16;
        litehtml::uint_ptr fh = pick_font(this, page_, fh_px);
        std::string disp = display_text();
        size_t best = disp.size();
        int best_dist = 1000000;
        size_t idx = 0;
        while (true) {
            std::string sub = disp.substr(0, idx);
            int w = page_->cb.text_width(page_->cb.user_data, sub.c_str(), fh);
            int d = std::abs((w + 6) - rel_x);
            if (d < best_dist) {
                best_dist = d;
                best = idx;
            }
            if (idx >= disp.size()) break;
            idx = next_utf8_boundary(disp, idx);
        }
        caret_ = best;
        page_->mark_dirty(false, true);
    } else {
        caret_ = value_.size();
    }
}

bool el_space_input::on_key(int key_code, const char* utf8_text, int mods) {
    if (get_attr("disabled") || get_attr("readonly")) return false;
    std::string t = input_type();
    if (t == "checkbox" || t == "radio") {
        if (key_code == 0x0020 || key_code == 0xff0d) {
            on_mouse_click(8, 8);
            return true;
        }
        return false;
    }
    if (is_button_like()) {
        if (key_code == 0xff0d || key_code == 0x0020) {
            on_mouse_click(8, 8);
            return true;
        }
        return false;
    }
    if (!is_text_like()) return false;

    bool changed = false;
    if ((mods & 4) != 0 && (key_code == 'a' || key_code == 'A' ||
                            (utf8_text && (utf8_text[0] == 'a' || utf8_text[0] == 'A')))) {
        select_all();
        return true;
    }
    if (key_code == 0xff08) { // BackSpace
        if (all_selected_) {
            value_.clear();
            caret_ = 0;
            all_selected_ = false;
            value_dirty_ = true;
            changed = true;
        } else if (caret_ > 0) {
            size_t prev = prev_utf8_boundary(value_, caret_);
            value_.erase(prev, caret_ - prev);
            caret_ = prev;
            value_dirty_ = true;
            changed = true;
        }
    } else if (key_code == 0xffff) { // Delete
        if (all_selected_) {
            value_.clear();
            caret_ = 0;
            all_selected_ = false;
            value_dirty_ = true;
            changed = true;
        } else if (caret_ < value_.size()) {
            size_t nxt = next_utf8_boundary(value_, caret_);
            value_.erase(caret_, nxt - caret_);
            value_dirty_ = true;
            changed = true;
        }
    } else if (key_code == 0xff51) { // Left
        all_selected_ = false;
        caret_ = prev_utf8_boundary(value_, caret_);
        if (page_) page_->mark_dirty(false, true);
        return true;
    } else if (key_code == 0xff53) { // Right
        all_selected_ = false;
        caret_ = next_utf8_boundary(value_, caret_);
        if (page_) page_->mark_dirty(false, true);
        return true;
    } else if (key_code == 0xff50) { // Home
        all_selected_ = false;
        caret_ = 0;
        if (page_) page_->mark_dirty(false, true);
        return true;
    } else if (key_code == 0xff57) { // End
        all_selected_ = false;
        caret_ = value_.size();
        if (page_) page_->mark_dirty(false, true);
        return true;
    } else if (key_code == 0xff0d || key_code == 0xff8d) { // Enter
        all_selected_ = false;
        if (page_) page_->submit_form_for(shared_from_this());
        return true;
    } else if ((mods & 4) == 0 && utf8_text && utf8_text[0] &&
               static_cast<unsigned char>(utf8_text[0]) >= 0x20 && utf8_text[0] != 0x7f) {
        if (all_selected_) {
            value_.clear();
            caret_ = 0;
            all_selected_ = false;
        }
        size_t len = std::strlen(utf8_text);
        if (const char* xl = get_attr("maxlength")) {
            int maxl = std::atoi(xl);
            if (maxl > 0 && static_cast<int>(value_.size() + len) > maxl) {
                return true;
            }
        }
        value_.insert(caret_, utf8_text, len);
        caret_ += len;
        value_dirty_ = true;
        changed = true;
    }

    if (changed) {
        if (page_) page_->mark_dirty(false, true);
        if (page_ && page_->dom) {
            auto self = shared_from_this();
            page_->dom->dispatch_ui_event(self, "input", true, true);
            page_->dom->dispatch_ui_event(self, "change", true, true);
        }
        return true;
    }
    return false;
}

std::shared_ptr<litehtml::render_item> el_space_input::create_render_item(
    const std::shared_ptr<litehtml::render_item>& /*parent_ri*/) {
    if (is_hidden()) {
        return litehtml::html_tag::create_render_item(nullptr);
    }
    return std::make_shared<litehtml::render_item_image>(shared_from_this());
}

// =========================================================================
// <textarea>
// =========================================================================

el_space_textarea::el_space_textarea(const std::shared_ptr<litehtml::document>& doc, SpacePage* page)
    : litehtml::html_tag(doc), page_(page) {}

void el_space_textarea::parse_attributes() {
    html_tag::parse_attributes();
    if (!value_dirty_) {
        std::string txt;
        get_text(txt);
        value_ = txt;
        caret_ = value_.size();
    }
}

const std::string& el_space_textarea::current_value() const {
    if (!value_dirty_ && value_.empty()) {
        std::string txt;
        get_text(txt);
        if (!txt.empty()) {
            value_ = txt;
        }
    }
    return value_;
}

void el_space_textarea::set_current_value(const std::string& v) {
    value_ = v;
    value_dirty_ = true;
    caret_ = std::min(caret_, value_.size());
    if (page_) page_->mark_dirty(false, true);
}

void el_space_textarea::select_all() {
    caret_ = current_value().size();
    all_selected_ = !value_.empty();
    if (page_) page_->mark_dirty(false, true);
}

bool el_space_textarea::check_validity(std::string* out_message) const {
    if (get_attr("disabled")) {
        if (out_message) out_message->clear();
        return true;
    }
    const std::string& v = current_value();
    if (get_attr("required") != nullptr && trim_ascii(v).empty()) {
        if (out_message) *out_message = "Please fill out this field.";
        return false;
    }
    if (out_message) out_message->clear();
    return true;
}

void el_space_textarea::get_content_size(litehtml::size& sz, litehtml::pixel_t /*max_width*/) {
    int cols = get_attr("cols") ? std::max(8, std::atoi(get_attr("cols"))) : 28;
    int rows = get_attr("rows") ? std::max(2, std::atoi(get_attr("rows"))) : 4;
    sz.width = static_cast<float>(cols * 8 + 12);
    sz.height = static_cast<float>(rows * 18 + 10);
}

void el_space_textarea::draw(litehtml::uint_ptr hdc, litehtml::pixel_t x, litehtml::pixel_t y,
                             const litehtml::position* clip,
                             const std::shared_ptr<litehtml::render_item>& ri) {
    html_tag::draw(hdc, x, y, clip, ri);
    if (!page_) return;

    litehtml::position pos = ri->pos();
    pos.x += x;
    pos.y += y;
    int px = static_cast<int>(std::round(pos.x.value()));
    int py = static_cast<int>(std::round(pos.y.value()));
    int pw = static_cast<int>(std::round(pos.width.value()));
    int ph = static_cast<int>(std::round(pos.height.value()));
    if (pw <= 0 || ph <= 0) return;

    const auto& cb = page_->cb;
    const bool focused = is_focused_el(page_, this);
    const bool dark = page_->dark_mode;
    const bool win98 = page_->is_win98;
    const bool vortex = page_->is_vortex;
    const bool use_pal = page_->has_palette && !win98 && !vortex;
    const SpaceThemePalette& pal = page_->palette;
    const int rad = win98 ? 0 : (use_pal ? std::clamp(static_cast<int>(pal.input_radius), 0, 10) : (vortex ? 5 : 6));
    int radii[8] = {rad, rad, rad, rad, rad, rad, rad, rad};

    uint32_t bg = web_color_to_argb(css().get_bg().m_color);
    const bool author_bg = (bg >> 24) != 0;
    const bool author_border = css().get_borders().is_visible();
    if (!author_bg) {
        if (win98) bg = 0xffffffffu;
        else if (vortex) bg = dark ? 0xff16202eu : 0xffffffffu;
        else if (use_pal) bg = pal.input_bg;
        else bg = dark ? 0xff1e2430u : 0xffffffffu;
        if (cb.fill_rect) cb.fill_rect(cb.user_data, px, py, pw, ph, bg, win98 ? nullptr : radii);
    }
    if (!author_border) {
        if (win98) {
            draw_win98_bevel(cb, px, py, pw, ph, true);
        } else if (vortex) {
            if (!author_bg && cb.fill_rect && pw > 4 && ph > 4) {
                int srad[8] = {std::max(0, rad - 1), std::max(0, rad - 1), 0, 0, 0, 0, 0, 0};
                cb.fill_rect(cb.user_data, px + 1, py + 1, pw - 2, 2,
                             dark ? 0x33000000u : 0x226888aau, srad);
            }
            uint32_t brd = focused ? 0xff3b94e6u : (dark ? 0xff49627eu : 0xff8ea6c2u);
            draw_box_border_uniform(cb, px, py, pw, ph, brd, focused ? 2 : 1, rad);
        } else {
            uint32_t bcol = use_pal
                ? (focused ? pal.input_focus_border : pal.input_border)
                : (focused ? 0xff3b82f6u : (dark ? 0xff475569u : 0xffcbd5e1u));
            draw_box_border_uniform(cb, px, py, pw, ph, bcol, focused ? 2 : 1, rad);
        }
    }

    int fh_px = 16;
    litehtml::uint_ptr fh = pick_font(this, page_, fh_px);
    const std::string& raw_val = current_value();
    const bool active_ime = focused && page_ && !page_->ime_preedit.empty();
    const size_t safe_caret = std::min(caret_, raw_val.size());
    std::string val = active_ime
        ? (raw_val.substr(0, safe_caret) + page_->ime_preedit + raw_val.substr(safe_caret))
        : raw_val;
    const size_t visual_caret = active_ime ? (safe_caret + page_->ime_preedit.size()) : safe_caret;
    const char* ph_attr = get_attr("placeholder");
    bool show_ph = val.empty() && ph_attr && *ph_attr;
    const std::string text_to_draw = show_ph ? std::string(ph_attr) : val;
    uint32_t fg = show_ph ? (use_pal ? pal.text_muted : (dark ? 0xff64748bu : 0xff94a3b8u))
                          : (web_color_to_argb(css().get_color()));
    if (!show_ph && (fg >> 24) == 0) fg = win98 ? 0xff000000u : (use_pal ? pal.input_text : (dark ? 0xfff1f5f9u : 0xff0f172au));

    if (cb.set_clip) cb.set_clip(cb.user_data, px + 4, py + 4, std::max(1, pw - 8), std::max(1, ph - 8), nullptr);
    int line_y = py + 6;
    int line_step = std::max(16, fh_px + 2);
    size_t start = 0;
    bool caret_drawn = false;
    while (start <= text_to_draw.size()) {
        size_t nl = text_to_draw.find('\n', start);
        size_t end = (nl == std::string::npos) ? text_to_draw.size() : nl;
        std::string line = text_to_draw.substr(start, end - start);
        if (active_ime && cb.fill_rect && visual_caret >= start && visual_caret <= end && safe_caret >= start) {
            std::string before_pre = text_to_draw.substr(start, safe_caret - start);
            int pre_x = px + 6 + (cb.text_width ? cb.text_width(cb.user_data, before_pre.c_str(), fh)
                                                : static_cast<int>(before_pre.size() * 8));
            int pre_w = cb.text_width ? cb.text_width(cb.user_data, page_->ime_preedit.c_str(), fh)
                                      : static_cast<int>(page_->ime_preedit.size() * 8);
            cb.fill_rect(cb.user_data, pre_x, line_y, pre_w + 2, line_step, 0x263b82f6u, nullptr);
            cb.fill_rect(cb.user_data, pre_x, line_y + fh_px + 1, std::max(2, pre_w), 2,
                         win98 ? 0xff000080u : (use_pal ? pal.accent : 0xff3b82f6u), nullptr);
        }
        if (!line.empty() && cb.draw_text) {
            cb.draw_text(cb.user_data, line.c_str(), fh, fg, px + 6, line_y, pw - 12, line_step, 0);
        }
        if (focused && !show_ph && !caret_drawn && visual_caret >= start && visual_caret <= end) {
            caret_drawn = true;
            std::string before = text_to_draw.substr(start, visual_caret - start);
            int cw = cb.text_width ? cb.text_width(cb.user_data, before.c_str(), fh)
                                   : static_cast<int>(before.size() * 8);
            if (page_) {
                page_->ime_caret_x = px + 6 + cw;
                page_->ime_caret_y = line_y;
                page_->ime_caret_h = line_step;
            }
            if (cb.fill_rect && (active_ime || (static_cast<int>(page_->now_ms / 500.0) % 2) == 0)) {
                cb.fill_rect(cb.user_data, px + 6 + cw, line_y, 1, std::max(12, fh_px),
                             win98 ? 0xff000000u : (use_pal ? pal.input_text : (dark ? 0xfff8fafcu : 0xff0f172au)), nullptr);
            }
        }
        line_y += line_step;
        if (nl == std::string::npos || line_y > py + ph) break;
        start = nl + 1;
    }
    if (focused && show_ph) {
        if (page_) {
            page_->ime_caret_x = px + 6;
            page_->ime_caret_y = py + 6;
            page_->ime_caret_h = line_step;
        }
        if (cb.fill_rect && (static_cast<int>(page_->now_ms / 500.0) % 2) == 0) {
            cb.fill_rect(cb.user_data, px + 6, py + 6, 1, std::max(12, fh_px),
                         win98 ? 0xff000000u : (use_pal ? pal.input_text : (dark ? 0xfff8fafcu : 0xff0f172au)), nullptr);
        }
    }
    if (cb.del_clip) cb.del_clip(cb.user_data);
}

void el_space_textarea::on_mouse_click(int /*rel_x*/, int /*rel_y*/) {
    caret_ = current_value().size();
    if (page_) page_->mark_dirty(false, true);
}

bool el_space_textarea::on_key(int key_code, const char* utf8_text, int mods) {
    if (get_attr("disabled") || get_attr("readonly")) return false;
    std::string& v = value_;
    if (!value_dirty_) v = current_value();
    bool changed = false;

    if (key_code == 0xff08) { // BackSpace
        if (caret_ > 0) {
            size_t prev = prev_utf8_boundary(v, caret_);
            v.erase(prev, caret_ - prev);
            caret_ = prev;
            value_dirty_ = true;
            changed = true;
        }
    } else if (key_code == 0xffff) {
        if (caret_ < v.size()) {
            size_t nxt = next_utf8_boundary(v, caret_);
            v.erase(caret_, nxt - caret_);
            value_dirty_ = true;
            changed = true;
        }
    } else if (key_code == 0xff51) {
        caret_ = prev_utf8_boundary(v, caret_);
        if (page_) page_->mark_dirty(false, true);
        return true;
    } else if (key_code == 0xff53) {
        caret_ = next_utf8_boundary(v, caret_);
        if (page_) page_->mark_dirty(false, true);
        return true;
    } else if (key_code == 0xff50) {
        caret_ = 0;
        if (page_) page_->mark_dirty(false, true);
        return true;
    } else if (key_code == 0xff57) {
        caret_ = v.size();
        if (page_) page_->mark_dirty(false, true);
        return true;
    } else if (key_code == 0xff0d || key_code == 0xff8d) {
        v.insert(caret_, 1, '\n');
        caret_ += 1;
        value_dirty_ = true;
        changed = true;
    } else if ((mods & 4) == 0 && utf8_text && utf8_text[0] &&
               static_cast<unsigned char>(utf8_text[0]) >= 0x20 && utf8_text[0] != 0x7f) {
        size_t len = std::strlen(utf8_text);
        v.insert(caret_, utf8_text, len);
        caret_ += len;
        value_dirty_ = true;
        changed = true;
    }

    if (changed) {
        if (page_) page_->mark_dirty(false, true);
        if (page_ && page_->dom) {
            auto self = shared_from_this();
            page_->dom->dispatch_ui_event(self, "input", true, true);
            page_->dom->dispatch_ui_event(self, "change", true, true);
        }
        return true;
    }
    return false;
}

std::shared_ptr<litehtml::render_item> el_space_textarea::create_render_item(
    const std::shared_ptr<litehtml::render_item>& /*parent_ri*/) {
    return std::make_shared<litehtml::render_item_image>(shared_from_this());
}

// =========================================================================
// <button>
// =========================================================================

el_space_button::el_space_button(const std::shared_ptr<litehtml::document>& doc, SpacePage* page)
    : litehtml::html_tag(doc), page_(page) {}

void el_space_button::parse_attributes() {
    html_tag::parse_attributes();
}

void el_space_button::draw(litehtml::uint_ptr hdc, litehtml::pixel_t x, litehtml::pixel_t y,
                           const litehtml::position* clip,
                           const std::shared_ptr<litehtml::render_item>& ri) {
    html_tag::draw(hdc, x, y, clip, ri);
    if (!page_ || (!page_->is_win98 && !page_->is_vortex)) return;
    if (!css().get_borders().is_visible()) {
        litehtml::position pos = ri->pos();
        pos.x += x - ri->padding_left() - ri->border_left();
        pos.y += y - ri->padding_top() - ri->border_top();
        int px = static_cast<int>(std::round(pos.x.value()));
        int py = static_cast<int>(std::round(pos.y.value()));
        int pw = static_cast<int>(std::round(ri->content_width().value()));
        int ph = static_cast<int>(std::round(ri->content_height().value()));
        if (page_->is_win98) {
            draw_win98_bevel(page_->cb, px, py, pw, ph, is_active_el(page_, this));
        } else {
            const bool active = is_active_el(page_, this);
            const bool focused = is_focused_el(page_, this);
            const bool dark = page_->dark_mode;
            // Semi-transparent Win7 glass sheen preserves html_tag text drawn above.
            uint32_t c0 = active ? 0x1e6088b0u : (dark ? 0x2690bce8u : 0x44ffffffu);
            uint32_t c1 = active ? 0x1278a4ccu : (dark ? 0x105882b0u : 0x1cffffffu);
            uint32_t c2 = active ? 0x18386088u : (dark ? 0x1c000000u : 0x146a88a8u);
            uint32_t c3 = active ? 0x1688b8e0u : (dark ? 0x185686b8u : 0x28ffffffu);
            uint32_t brd = focused ? 0xff3b94e6u : (dark ? 0xff5a7594u : 0xff8ea6c2u);
            uint32_t rim = dark ? 0x55a8d4ffu : 0x99ffffffu;
            draw_aero_gloss_box(page_->cb, px, py, pw, ph, 5, c0, c1, c2, c3, brd, rim);
        }
    }
}

void el_space_button::on_click() {
    html_tag::on_click();
    if (get_attr("disabled") || !page_) return;
    const char* t = get_attr("type");
    std::string type = t ? to_lower_ascii(t) : "submit";
    if (type == "submit") {
        page_->submit_form_for(shared_from_this());
    }
}

std::string el_space_button::current_value() const {
    if (const char* v = get_attr("value")) return v;
    std::string t;
    get_text(t);
    return t;
}

void el_space_button::set_current_value(const std::string& v) {
    set_attr("value", v.c_str());
}

// =========================================================================
// <select>
// =========================================================================

el_space_select::el_space_select(const std::shared_ptr<litehtml::document>& doc, SpacePage* page)
    : litehtml::html_tag(doc), page_(page) {}

void el_space_select::parse_attributes() {
    html_tag::parse_attributes();
    init_selected_ = false;
    rebuild_options();
}

void el_space_select::rebuild_options() const {
    options_.clear();
    int first_sel = -1;
    std::vector<litehtml::element::ptr> stk;
    for (const auto& ch : static_cast<const litehtml::element*>(this)->children()) stk.push_back(ch);
    for (size_t i = 0; i < stk.size(); ++i) {
        const auto& el = stk[i];
        const char* tag = el->get_tagName();
        if (tag && std::strcmp(tag, "option") == 0) {
            std::string label;
            el->get_text(label);
            label = trim_ascii(label);
            const char* val_attr = el->get_attr("value");
            std::string val = val_attr ? std::string(val_attr) : label;
            bool disabled = (el->get_attr("disabled") != nullptr);
            if (el->get_attr("selected") != nullptr && first_sel < 0) {
                first_sel = static_cast<int>(options_.size());
            }
            options_.push_back({val, label, disabled});
        } else if (tag && std::strcmp(tag, "optgroup") == 0) {
            for (const auto& gc : el->children()) stk.push_back(gc);
        }
    }
    if (!init_selected_) {
        init_selected_ = true;
        if (first_sel >= 0) selected_index_ = first_sel;
        else if (!options_.empty()) selected_index_ = 0;
        else selected_index_ = -1;
    } else if (selected_index_ >= static_cast<int>(options_.size())) {
        selected_index_ = options_.empty() ? -1 : 0;
    }
}

const std::vector<SelectOptionItem>& el_space_select::options() const {
    rebuild_options();
    return options_;
}

int el_space_select::selected_index() const {
    rebuild_options();
    return selected_index_;
}

void el_space_select::set_selected_index(int idx) {
    rebuild_options();
    if (idx >= -1 && idx < static_cast<int>(options_.size())) {
        selected_index_ = idx;
        init_selected_ = true;
        if (page_) page_->mark_dirty(false, true);
    }
}

std::string el_space_select::current_value() const {
    rebuild_options();
    if (selected_index_ >= 0 && selected_index_ < static_cast<int>(options_.size())) {
        return options_[selected_index_].value;
    }
    return "";
}

void el_space_select::set_current_value(const std::string& v) {
    rebuild_options();
    for (size_t i = 0; i < options_.size(); ++i) {
        if (options_[i].value == v) {
            selected_index_ = static_cast<int>(i);
            init_selected_ = true;
            if (page_) page_->mark_dirty(false, true);
            return;
        }
    }
}

void el_space_select::get_content_size(litehtml::size& sz, litehtml::pixel_t /*max_width*/) {
    rebuild_options();
    int fh_px = 16;
    litehtml::uint_ptr fh = pick_font(this, page_, fh_px);
    int max_w = 80;
    for (const auto& opt : options_) {
        int tw = (page_ && page_->cb.text_width)
                     ? page_->cb.text_width(page_->cb.user_data, opt.label.c_str(), fh)
                     : static_cast<int>(opt.label.size() * 8);
        max_w = std::max(max_w, tw + 34);
    }
    sz.width = static_cast<float>(max_w);
    sz.height = static_cast<float>(std::max(24, fh_px + 8));
}

void el_space_select::draw(litehtml::uint_ptr hdc, litehtml::pixel_t x, litehtml::pixel_t y,
                           const litehtml::position* clip,
                           const std::shared_ptr<litehtml::render_item>& ri) {
    html_tag::draw(hdc, x, y, clip, ri);
    if (!page_) return;
    rebuild_options();

    litehtml::position pos = ri->pos();
    pos.x += x;
    pos.y += y;
    int px = static_cast<int>(std::round(pos.x.value()));
    int py = static_cast<int>(std::round(pos.y.value()));
    int pw = static_cast<int>(std::round(pos.width.value()));
    int ph = static_cast<int>(std::round(pos.height.value()));
    if (pw <= 0 || ph <= 0) return;

    const auto& cb = page_->cb;
    const bool focused = is_focused_el(page_, this);
    const bool dark = page_->dark_mode;
    const bool win98 = page_->is_win98;
    const bool vortex = page_->is_vortex;
    const bool use_pal = page_->has_palette && !win98 && !vortex;
    const SpaceThemePalette& pal = page_->palette;
    const int rad = win98 ? 0 : (use_pal ? std::clamp(static_cast<int>(pal.input_radius), 0, 10) : 5);
    int radii[8] = {rad, rad, rad, rad, rad, rad, rad, rad};

    uint32_t bg = web_color_to_argb(css().get_bg().m_color);
    const bool author_bg = (bg >> 24) != 0;
    if (!author_bg) {
        if (win98) bg = 0xffffffffu;
        else if (vortex) bg = dark ? 0xff162334u : 0xffeef6ffu;
        else if (use_pal) bg = pal.input_bg;
        else bg = dark ? 0xff1e2430u : 0xffffffffu;
    }

    if (win98) {
        if (cb.fill_rect) cb.fill_rect(cb.user_data, px, py, pw, ph, bg, nullptr);
        draw_win98_bevel(cb, px, py, pw, ph, true);
        int bw = std::min(18, pw - 4);
        if (cb.fill_rect) cb.fill_rect(cb.user_data, px + pw - bw - 2, py + 2, bw, ph - 4, 0xffc0c0c0u, nullptr);
        draw_win98_bevel(cb, px + pw - bw - 2, py + 2, bw, ph - 4, false);
    } else if (vortex) {
        uint32_t brd = focused ? 0xff3b94e6u : (dark ? 0xff526e8eu : 0xff8ea6c2u);
        uint32_t rim = dark ? 0x449ac5f0u : 0x99ffffffu;
        if (!author_bg) {
            uint32_t c0 = dark ? 0xff2a3c52u : 0xffffffffu;
            uint32_t c1 = dark ? 0xff1f2e42u : 0xfff0f6fdu;
            uint32_t c2 = dark ? 0xff162334u : 0xffe0ecf9u;
            uint32_t c3 = dark ? 0xff21334au : 0xffeef6ffu;
            draw_aero_gloss_box(cb, px, py, pw, ph, rad, c0, c1, c2, c3, brd, rim);
        } else {
            if (cb.fill_rect) cb.fill_rect(cb.user_data, px, py, pw, ph, bg, radii);
            draw_box_border_uniform(cb, px, py, pw, ph, brd, focused ? 2 : 1, rad);
        }
        int bw = std::min(20, pw - 6);
        if (bw > 6 && ph > 6 && cb.fill_rect) {
            int btn_x = px + pw - bw - 2;
            cb.fill_rect(cb.user_data, btn_x - 1, py + 3, 1, ph - 6,
                         dark ? 0x557094b8u : 0x557fa0c4u, nullptr);
            int br[8] = {0, std::max(0, rad - 1), std::max(0, rad - 1), 0, 0, 0, 0, 0};
            cb.fill_rect(cb.user_data, btn_x, py + 2, bw, (ph - 4) / 2,
                         dark ? 0x2690bce8u : 0x66ffffffu, br);
        }
        if (focused) {
            draw_box_border_uniform(cb, px, py, pw, ph, 0xff3b94e6u, 2, rad);
        }
    } else {
        if (cb.fill_rect) cb.fill_rect(cb.user_data, px, py, pw, ph, bg, radii);
        uint32_t bcol = use_pal
            ? (focused ? pal.input_focus_border : pal.input_border)
            : (focused ? 0xff3b82f6u : (dark ? 0xff475569u : 0xffcbd5e1u));
        draw_box_border_uniform(cb, px, py, pw, ph, bcol, focused ? 2 : 1, rad);
    }

    int fh_px = 16;
    litehtml::uint_ptr fh = pick_font(this, page_, fh_px);
    uint32_t fg = web_color_to_argb(css().get_color());
    if ((fg >> 24) == 0) fg = win98 ? 0xff000000u : (use_pal ? pal.input_text : (dark ? 0xfff1f5f9u : 0xff0f172au));

    std::string label;
    if (selected_index_ >= 0 && selected_index_ < static_cast<int>(options_.size())) {
        label = options_[selected_index_].label;
    }
    int ty = py + std::max(2, (ph - fh_px) / 2);
    if (cb.draw_text && !label.empty()) {
        cb.draw_text(cb.user_data, label.c_str(), fh, fg, px + 7, ty, std::max(1, pw - 28), ph - 4, 0);
    }
    if (cb.draw_text) {
        cb.draw_text(cb.user_data, "v", fh, fg, px + pw - 16, ty, 14, ph - 4, 0);
    }
}

void el_space_select::on_mouse_click(const litehtml::position& abs_pos) {
    if (get_attr("disabled") || !page_ || !page_->cb.on_select_popup || !page_->dom) return;
    rebuild_options();
    if (options_.empty()) return;
    std::string items_tsv;
    for (size_t i = 0; i < options_.size(); ++i) {
        if (i > 0) items_tsv.push_back('\n');
        for (char ch : options_[i].label) {
            items_tsv.push_back(ch == '\n' ? ' ' : ch);
        }
    }
    uint64_t nid = page_->dom->intern_node(shared_from_this());
    page_->cb.on_select_popup(
        page_->cb.user_data, nid,
        static_cast<int>(abs_pos.x.value()) - page_->scroll_x,
        static_cast<int>(abs_pos.y.value()) - page_->scroll_y,
        static_cast<int>(abs_pos.width.value()),
        static_cast<int>(abs_pos.height.value()),
        items_tsv.c_str(), selected_index_);
}

std::shared_ptr<litehtml::render_item> el_space_select::create_render_item(
    const std::shared_ptr<litehtml::render_item>& /*parent_ri*/) {
    return std::make_shared<litehtml::render_item_image>(shared_from_this());
}

// =========================================================================
// <canvas>
// =========================================================================

el_space_canvas::el_space_canvas(const std::shared_ptr<litehtml::document>& doc, SpacePage* page)
    : litehtml::html_tag(doc), page_(page) {}

void el_space_canvas::parse_attributes() {
    int w = 300;
    int h = 150;
    if (const char* wa = get_attr("width")) {
        int pw = std::atoi(wa);
        if (pw > 0 && pw <= 4096) w = pw;
    }
    if (const char* ha = get_attr("height")) {
        int ph = std::atoi(ha);
        if (ph > 0 && ph <= 4096) h = ph;
    }
    if (w != canvas_.width || h != canvas_.height) {
        canvas_.resize(w, h);
    }
    html_tag::parse_attributes();
}

void el_space_canvas::resize_canvas(int w, int h) {
    w = std::clamp(w, 1, 4096);
    h = std::clamp(h, 1, 4096);
    canvas_.resize(w, h);
    if (page_) page_->mark_dirty(true, true);
}

void el_space_canvas::get_content_size(litehtml::size& sz, litehtml::pixel_t /*max_width*/) {
    sz.width = static_cast<float>(canvas_.width);
    sz.height = static_cast<float>(canvas_.height);
}

void el_space_canvas::draw(litehtml::uint_ptr hdc, litehtml::pixel_t x, litehtml::pixel_t y,
                           const litehtml::position* clip,
                           const std::shared_ptr<litehtml::render_item>& ri) {
    html_tag::draw(hdc, x, y, clip, ri);
    if (!page_) return;

    litehtml::position pos = ri->pos();
    pos.x += x;
    pos.y += y;
    int px = static_cast<int>(std::round(pos.x.value()));
    int py = static_cast<int>(std::round(pos.y.value()));
    int pw = static_cast<int>(std::round(pos.width.value()));
    int ph = static_cast<int>(std::round(pos.height.value()));
    if (pw <= 0 || ph <= 0) return;

    const auto& cb = page_->cb;
    if (cb.draw_rgba_blit && !canvas_.pixels.empty()) {
        cb.draw_rgba_blit(cb.user_data, canvas_.pixels.data(), canvas_.width, canvas_.height, px, py, pw, ph);
    }

    if (!canvas_.text_cmds.empty() && cb.create_font && cb.draw_text && cb.delete_font) {
        double sx = static_cast<double>(pw) / std::max(1, canvas_.width);
        double sy = static_cast<double>(ph) / std::max(1, canvas_.height);
        if (cb.set_clip) cb.set_clip(cb.user_data, px, py, pw, ph, nullptr);
        for (const auto& cmd : canvas_.text_cmds) {
            int fsz = std::max(6, static_cast<int>(std::round(cmd.size * sy)));
            int h_out = fsz, a_out = fsz, d_out = 0, x_out = fsz / 2;
            uint64_t fh = cb.create_font(cb.user_data, cmd.family.c_str(), fsz, cmd.weight,
                                         cmd.italic ? 1 : 0, 0, &h_out, &a_out, &d_out, &x_out);
            int tx = px + static_cast<int>(std::round(cmd.x * sx));
            int ty = py + static_cast<int>(std::round(cmd.y * sy));
            cb.draw_text(cb.user_data, cmd.text.c_str(), fh, cmd.argb, tx, ty, pw, h_out + 4, 0);
            cb.delete_font(cb.user_data, fh);
        }
        if (cb.del_clip) cb.del_clip(cb.user_data);
    }
}

std::shared_ptr<litehtml::render_item> el_space_canvas::create_render_item(
    const std::shared_ptr<litehtml::render_item>& /*parent_ri*/) {
    return std::make_shared<litehtml::render_item_image>(shared_from_this());
}

// =========================================================================
// Inline <svg> (with <symbol>/<use>, CSS styling, and resvg host rendering)
// =========================================================================

namespace {

std::string svg_xml_escape(const std::string& s) {
    std::string out;
    out.reserve(s.size() + 8);
    for (char c : s) {
        switch (c) {
        case '&': out += "&amp;"; break;
        case '<': out += "&lt;"; break;
        case '>': out += "&gt;"; break;
        case '"': out += "&quot;"; break;
        default: out.push_back(c); break;
        }
    }
    return out;
}

std::string format_hex_color(const litehtml::web_color& c) {
    char buf[16];
    std::snprintf(buf, sizeof(buf), "#%02x%02x%02x", c.red, c.green, c.blue);
    return std::string(buf);
}

std::string resolve_svg_paint(const std::string& raw, const std::string& cur_hex) {
    std::string trimmed = trim_ascii(raw);
    if (trimmed.empty()) return "";
    std::string low = to_lower_ascii(trimmed);
    if (low == "currentcolor") return cur_hex;
    if (low == "inherit" || low == "initial" || low == "unset") return "";
    return trimmed;
}

std::string fix_svg_tag_name(const std::string& raw) {
    std::string l = to_lower_ascii(raw);
    if (l == "lineargradient") return "linearGradient";
    if (l == "radialgradient") return "radialGradient";
    if (l == "clippath") return "clipPath";
    if (l == "foreignobject") return "foreignObject";
    if (l == "textpath") return "textPath";
    if (l == "fegaussianblur") return "feGaussianBlur";
    if (l == "fecolormatrix") return "feColorMatrix";
    if (l == "feturbulence") return "feTurbulence";
    if (l == "feblend") return "feBlend";
    if (l == "fecomposite") return "feComposite";
    if (l == "fedropshadow") return "feDropShadow";
    if (l == "feflood") return "feFlood";
    if (l == "feoffset") return "feOffset";
    if (l == "femerge") return "feMerge";
    if (l == "femergenode") return "feMergeNode";
    return l;
}

std::string fix_svg_attr_name(const std::string& raw) {
    std::string l = to_lower_ascii(raw);
    if (l == "viewbox") return "viewBox";
    if (l == "preserveaspectratio") return "preserveAspectRatio";
    if (l == "gradientunits") return "gradientUnits";
    if (l == "gradienttransform") return "gradientTransform";
    if (l == "spreadmethod") return "spreadMethod";
    if (l == "clippathunits") return "clipPathUnits";
    if (l == "maskunits") return "maskUnits";
    if (l == "maskcontentunits") return "maskContentUnits";
    if (l == "patternunits") return "patternUnits";
    if (l == "patterntransform") return "patternTransform";
    if (l == "markerwidth") return "markerWidth";
    if (l == "markerheight") return "markerHeight";
    if (l == "markerunits") return "markerUnits";
    if (l == "refx") return "refX";
    if (l == "refy") return "refY";
    if (l == "stddeviation") return "stdDeviation";
    if (l == "basefrequency") return "baseFrequency";
    if (l == "numoctaves") return "numOctaves";
    if (l == "stitchtiles") return "stitchTiles";
    if (l == "xlink:href") return "href";
    if (l == "textlength") return "textLength";
    if (l == "startoffset") return "startOffset";
    if (l == "lengthadjust") return "lengthAdjust";
    return l;
}

litehtml::element::ptr find_doc_element_by_id(const litehtml::element::ptr& root, const std::string& id) {
    if (!root || id.empty()) return nullptr;
    std::vector<litehtml::element::ptr> stk = {root};
    while (!stk.empty()) {
        auto cur = stk.back();
        stk.pop_back();
        if (!cur->is_text()) {
            if (const char* cur_id = cur->get_attr("id")) {
                if (id == cur_id) return cur;
            }
        }
        for (auto it = cur->children().rbegin(); it != cur->children().rend(); ++it) {
            stk.push_back(*it);
        }
    }
    return nullptr;
}

bool parse_viewbox(const char* vb, float& out_w, float& out_h) {
    if (!vb || !*vb) return false;
    std::string s(vb);
    for (char& ch : s) if (ch == ',') ch = ' ';
    std::istringstream iss(s);
    float x = 0, y = 0, w = 0, h = 0;
    if ((iss >> x >> y >> w >> h) && w > 0.0f && h > 0.0f) {
        out_w = w;
        out_h = h;
        return true;
    }
    return false;
}

void serialize_svg_child(const litehtml::element::ptr& el,
                         const litehtml::element::ptr& doc_root,
                         const std::string& inherited_hex,
                         std::string& out,
                         std::string& hoisted_viewbox,
                         int depth) {
    if (!el || depth > 12) return;
    if (el->is_text()) {
        std::string txt;
        el->get_text(txt);
        out += svg_xml_escape(txt);
        return;
    }
    if (el->css().get_display() == litehtml::display_none &&
        (!el->get_tagName() || to_lower_ascii(el->get_tagName()) != "defs")) {
        return;
    }
    std::string tag = fix_svg_tag_name(el->get_tagName() ? el->get_tagName() : "");
    if (tag.empty() || tag == "title" || tag == "desc" || tag == "metadata" || tag == "style") return;

    std::string cur_hex = inherited_hex;
    if (el->css().get_color().alpha > 0) {
        cur_hex = format_hex_color(el->css().get_color());
    }

    auto* htag = dynamic_cast<const litehtml::html_tag*>(el.get());

    // Inline <use href="#id"> against document <symbol>/<g>/shape definitions
    if (tag == "use") {
        const char* href = el->get_attr("href");
        if (!href || !*href) href = el->get_attr("xlink:href");
        if (href && href[0] == '#') {
            std::string ref_id(href + 1);
            if (auto target = find_doc_element_by_id(doc_root, ref_id)) {
                std::string ttag = to_lower_ascii(target->get_tagName() ? target->get_tagName() : "");
                const char* tvb = target->get_attr("viewbox");
                const bool has_box_attrs = el->get_attr("x") || el->get_attr("y") ||
                                           el->get_attr("width") || el->get_attr("height");
                if (ttag == "symbol" && has_box_attrs) {
                    // Positioned/sized nested <use x="" y="" width="" height=""/> -> emit nested <svg>!
                    out += "<svg";
                    if (tvb && *tvb) {
                        out += " viewBox=\"" + svg_xml_escape(tvb) + "\"";
                    }
                    if (htag) {
                        for (const auto& kv : htag->attrs()) {
                            std::string ak = fix_svg_attr_name(kv.first);
                            if (ak == "href" || ak == "id" || ak == "class" || ak == "viewBox") continue;
                            std::string av = (ak == "fill" || ak == "stroke") ? resolve_svg_paint(kv.second, cur_hex) : kv.second;
                            if (av.empty() && (ak == "fill" || ak == "stroke")) continue;
                            out += " " + ak + "=\"" + svg_xml_escape(av) + "\"";
                        }
                    }
                    out += ">";
                    for (const auto& ch : target->children()) {
                        serialize_svg_child(ch, doc_root, cur_hex, out, hoisted_viewbox, depth + 1);
                    }
                    out += "</svg>";
                } else {
                    if (hoisted_viewbox.empty() && tvb && *tvb) {
                        hoisted_viewbox = tvb;
                    }
                    out += "<g";
                    if (htag) {
                        for (const auto& kv : htag->attrs()) {
                            std::string ak = fix_svg_attr_name(kv.first);
                            if (ak == "href" || ak == "id" || ak == "class" || ak == "width" || ak == "height") continue;
                            std::string av = (ak == "fill" || ak == "stroke") ? resolve_svg_paint(kv.second, cur_hex) : kv.second;
                            if (av.empty() && (ak == "fill" || ak == "stroke")) continue;
                            out += " " + ak + "=\"" + svg_xml_escape(av) + "\"";
                        }
                    }
                    out += ">";
                    if (ttag == "symbol") {
                        for (const auto& ch : target->children()) {
                            serialize_svg_child(ch, doc_root, cur_hex, out, hoisted_viewbox, depth + 1);
                        }
                    } else {
                        serialize_svg_child(target, doc_root, cur_hex, out, hoisted_viewbox, depth + 1);
                    }
                    out += "</g>";
                }
            }
        }
        return;
    }

    out += "<" + tag;
    bool has_fill = false, has_stroke = false, has_sw = false, has_lc = false, has_lj = false;
    if (htag) {
        for (const auto& kv : htag->attrs()) {
            std::string ak = fix_svg_attr_name(kv.first);
            if (ak == "class" || ak == "style" || ak.rfind("aria-", 0) == 0 || ak.rfind("data-", 0) == 0) {
                continue;
            }
            if (ak == "fill") has_fill = true;
            else if (ak == "stroke") has_stroke = true;
            else if (ak == "stroke-width") has_sw = true;
            else if (ak == "stroke-linecap") has_lc = true;
            else if (ak == "stroke-linejoin") has_lj = true;
            std::string av = (ak == "fill" || ak == "stroke") ? resolve_svg_paint(kv.second, cur_hex) : kv.second;
            if (av.empty() && (ak == "fill" || ak == "stroke")) continue;
            out += " " + ak + "=\"" + svg_xml_escape(av) + "\"";
        }
    }
    // Inject CSS-computed fill/stroke properties (e.g. .brand-mark .m1 { fill: var(--fg); })
    if (!has_fill && !el->css().get_svg_fill().empty()) {
        std::string f = resolve_svg_paint(el->css().get_svg_fill(), cur_hex);
        if (!f.empty()) out += " fill=\"" + svg_xml_escape(f) + "\"";
    }
    if (!has_stroke && !el->css().get_svg_stroke().empty()) {
        std::string s = resolve_svg_paint(el->css().get_svg_stroke(), cur_hex);
        if (!s.empty()) out += " stroke=\"" + svg_xml_escape(s) + "\"";
    }
    if (!has_sw && el->css().get_svg_stroke_width().val() > 0.0f) {
        char buf[32];
        std::snprintf(buf, sizeof(buf), "%.3g", el->css().get_svg_stroke_width().val());
        out += " stroke-width=\"";
        out += buf;
        out += "\"";
    }
    if (!has_lc && !el->css().get_svg_stroke_linecap().empty()) {
        out += " stroke-linecap=\"" + svg_xml_escape(el->css().get_svg_stroke_linecap()) + "\"";
    }
    if (!has_lj && !el->css().get_svg_stroke_linejoin().empty()) {
        out += " stroke-linejoin=\"" + svg_xml_escape(el->css().get_svg_stroke_linejoin()) + "\"";
    }
    if (el->css().get_opacity() < 0.999f) {
        char buf[32];
        std::snprintf(buf, sizeof(buf), "%.3g", el->css().get_opacity());
        out += " opacity=\"";
        out += buf;
        out += "\"";
    }

    const bool is_leaf_shape = (tag == "path" || tag == "circle" || tag == "rect" || tag == "line" ||
                                tag == "ellipse" || tag == "polygon" || tag == "polyline");
    if (is_leaf_shape) {
        // HTML5 innerHTML fragments can mis-nest sibling shapes (e.g. <circle/><path/> -> <circle><path/></circle>).
        // Always self-close SVG leaf geometry first, then emit any nested children as siblings!
        out += "/>";
        for (const auto& ch : el->children()) {
            if (!ch->is_text()) {
                serialize_svg_child(ch, doc_root, cur_hex, out, hoisted_viewbox, depth + 1);
            }
        }
    } else if (el->children().empty()) {
        out += "/>";
    } else {
        out += ">";
        for (const auto& ch : el->children()) {
            serialize_svg_child(ch, doc_root, cur_hex, out, hoisted_viewbox, depth + 1);
        }
        out += "</" + tag + ">";
    }
}

uint32_t parse_svg_color_argb(const std::string& raw, uint32_t fallback_argb) {
    std::string s = to_lower_ascii(trim_ascii(raw));
    if (s.empty() || s == "currentcolor" || s == "inherit") return fallback_argb;
    if (s == "none" || s == "transparent") return 0u;
    if (s == "white") return 0xffffffffu;
    if (s == "black") return 0xff000000u;
    if (s[0] == '#') {
        unsigned r = 0, g = 0, b = 0, a = 255;
        if (s.size() == 4) {
            std::sscanf(s.c_str() + 1, "%1x%1x%1x", &r, &g, &b);
            r *= 17; g *= 17; b *= 17;
            return (a << 24) | (r << 16) | (g << 8) | b;
        }
        if (s.size() == 7) {
            std::sscanf(s.c_str() + 1, "%2x%2x%2x", &r, &g, &b);
            return (a << 24) | (r << 16) | (g << 8) | b;
        }
        if (s.size() == 9) {
            std::sscanf(s.c_str() + 1, "%2x%2x%2x%2x", &r, &g, &b, &a);
            return (a << 24) | (r << 16) | (g << 8) | b;
        }
    }
    if (s.rfind("rgb(", 0) == 0 || s.rfind("rgba(", 0) == 0) {
        size_t lp = s.find('(');
        size_t rp = s.find(')');
        if (lp != std::string::npos && rp != std::string::npos && rp > lp + 1) {
            std::string inner = s.substr(lp + 1, rp - lp - 1);
            for (char& ch : inner) if (ch == ',' || ch == '/') ch = ' ';
            std::istringstream iss(inner);
            float r = 0, g = 0, b = 0, a = 1.0f;
            if (iss >> r >> g >> b) {
                if (!(iss >> a)) a = 1.0f;
                unsigned ri = static_cast<unsigned>(std::clamp(std::round(r), 0.0f, 255.0f));
                unsigned gi = static_cast<unsigned>(std::clamp(std::round(g), 0.0f, 255.0f));
                unsigned bi = static_cast<unsigned>(std::clamp(std::round(b), 0.0f, 255.0f));
                unsigned ai = static_cast<unsigned>(std::clamp(std::round((a <= 1.0f ? a * 255.0f : a)), 0.0f, 255.0f));
                return (ai << 24) | (ri << 16) | (gi << 8) | bi;
            }
        }
    }
    return fallback_argb;
}

void collect_plain_text(const litehtml::element::ptr& el, std::string& out) {
    if (!el) return;
    if (el->is_text()) {
        std::string t;
        el->get_text(t);
        out += t;
        return;
    }
    for (const auto& ch : el->children()) {
        collect_plain_text(ch, out);
    }
}

void draw_svg_text_nodes(const litehtml::element::ptr& el, SpacePage* page,
                         int svg_x, int svg_y, float vb_x, float vb_y, float sx, float sy,
                         uint32_t inherited_argb, float inherited_op, int depth) {
    if (!el || !page || !page->cb.draw_text || !page->cb.create_font || depth > 10) return;
    if (el->is_text()) return;
    if (el->css().get_display() == litehtml::display_none) return;
    float op = inherited_op * el->css().get_opacity();
    if (op < 0.001f) return;

    uint32_t cur_argb = inherited_argb;
    if (el->css().get_color().alpha > 0) cur_argb = web_color_to_argb(el->css().get_color());
    if (!el->css().get_svg_fill().empty()) {
        cur_argb = parse_svg_color_argb(el->css().get_svg_fill(), cur_argb);
    }
    if (const char* fa = el->get_attr("fill")) {
        cur_argb = parse_svg_color_argb(fa, cur_argb);
    }

    std::string tag = to_lower_ascii(el->get_tagName() ? el->get_tagName() : "");
    if (tag == "text") {
        std::string txt;
        collect_plain_text(el, txt);
        txt = trim_ascii(txt);
        if (!txt.empty() && ((cur_argb >> 24) & 0xFFu) > 0) {
            float tx = el->get_attr("x") ? static_cast<float>(std::atof(el->get_attr("x"))) : 0.0f;
            float ty = el->get_attr("y") ? static_cast<float>(std::atof(el->get_attr("y"))) : 0.0f;
            if (const char* dx = el->get_attr("dx")) tx += static_cast<float>(std::atof(dx));
            if (const char* dy = el->get_attr("dy")) ty += static_cast<float>(std::atof(dy));

            float fs = el->get_attr("font-size")
                           ? static_cast<float>(std::atof(el->get_attr("font-size")))
                           : std::max(12.0f, el->css().get_font_size().value());
            if (fs <= 0.0f) fs = 16.0f;
            int scaled_px = std::clamp(static_cast<int>(std::round(fs * std::min(sx, sy))), 7, 128);

            int weight = 400;
            if (const char* fw = el->get_attr("font-weight")) {
                std::string fws = to_lower_ascii(fw);
                if (fws == "bold" || fws == "bolder") weight = 700;
                else {
                    int parsed_w = std::atoi(fw);
                    if (parsed_w > 0) weight = parsed_w;
                }
            }
            const char* fam = el->get_attr("font-family");
            if (!fam || !*fam) fam = "sans-serif";

            int fh = scaled_px, asc = scaled_px, desc = 2, xh = scaled_px / 2;
            uint64_t font_h = page->cb.create_font(page->cb.user_data, fam, scaled_px, weight, 0, 0,
                                                   &fh, &asc, &desc, &xh);
            int tw = page->cb.text_width ? page->cb.text_width(page->cb.user_data, txt.c_str(), font_h) : 0;
            int draw_x = svg_x + static_cast<int>(std::round((tx - vb_x) * sx));
            int draw_y = svg_y + static_cast<int>(std::round((ty - vb_y) * sy)) - asc;
            if (const char* anchor = el->get_attr("text-anchor")) {
                std::string a = to_lower_ascii(anchor);
                if (a == "middle") draw_x -= tw / 2;
                else if (a == "end") draw_x -= tw;
            }
            uint32_t final_argb = cur_argb;
            if (op < 0.999f) {
                unsigned a = static_cast<unsigned>(std::round(((final_argb >> 24) & 0xFFu) * op));
                final_argb = (a << 24) | (final_argb & 0x00FFFFFFu);
            }
            page->cb.draw_text(page->cb.user_data, txt.c_str(), font_h, final_argb,
                               draw_x, draw_y, tw, fh, 0);
            if (page->cb.delete_font) page->cb.delete_font(page->cb.user_data, font_h);
        }
        return;
    }
    if (tag == "defs" || tag == "symbol" || tag == "title" || tag == "desc") return;
    for (const auto& ch : el->children()) {
        draw_svg_text_nodes(ch, page, svg_x, svg_y, vb_x, vb_y, sx, sy, cur_argb, op, depth + 1);
    }
}

} // namespace

el_space_svg::el_space_svg(const std::shared_ptr<litehtml::document>& doc, SpacePage* page)
    : litehtml::html_tag(doc), page_(page) {}

bool el_space_svg::is_sprite_only() const {
    if (const char* cls = get_attr("class")) {
        std::string c = " " + to_lower_ascii(cls) + " ";
        if (c.find(" sprite ") != std::string::npos) return true;
    }
    if (const char* wa = get_attr("width")) {
        if (std::strcmp(wa, "0") == 0) return true;
    }
    if (const char* ha = get_attr("height")) {
        if (std::strcmp(ha, "0") == 0) return true;
    }
    bool has_drawable = false;
    for (const auto& ch : static_cast<const litehtml::element*>(this)->children()) {
        if (ch->is_text()) continue;
        std::string t = to_lower_ascii(ch->get_tagName() ? ch->get_tagName() : "");
        if (t != "defs" && t != "symbol" && t != "title" && t != "desc" && t != "metadata" && t != "style") {
            has_drawable = true;
            break;
        }
    }
    return !has_drawable;
}

void el_space_svg::parse_attributes() {
    html_tag::parse_attributes();
    if (const char* w = get_attr("width")) {
        map_to_dimension_property(litehtml::_width_, w);
    }
    if (const char* h = get_attr("height")) {
        map_to_dimension_property(litehtml::_height_, h);
    }
}

void el_space_svg::get_content_size(litehtml::size& sz, litehtml::pixel_t /*max_width*/) {
    if (is_sprite_only()) {
        sz.width = 0_px;
        sz.height = 0_px;
        return;
    }
    float w = 0.0f, h = 0.0f;
    if (const char* wa = get_attr("width")) w = static_cast<float>(std::atof(wa));
    if (const char* ha = get_attr("height")) h = static_cast<float>(std::atof(ha));
    if (w <= 0.0f || h <= 0.0f) {
        float vw = 0.0f, vh = 0.0f;
        if (parse_viewbox(get_attr("viewbox"), vw, vh)) {
            if (w <= 0.0f && h <= 0.0f) {
                w = vw;
                h = vh;
            } else if (w <= 0.0f) {
                w = h * (vw / vh);
            } else {
                h = w * (vh / vw);
            }
        }
    }
    if (w <= 0.0f) w = std::max(14.0f, css().get_font_size().value());
    if (h <= 0.0f) h = w;
    sz.width = w;
    sz.height = h;
}

std::string el_space_svg::build_svg_xml(int target_w, int target_h) const {
    auto doc = get_document();
    litehtml::element::ptr doc_root = doc ? doc->root() : nullptr;
    std::string cur_hex = format_hex_color(css().get_color());
    std::string hoisted_vb;
    std::string body;
    for (const auto& ch : static_cast<const litehtml::element*>(this)->children()) {
        serialize_svg_child(ch, doc_root, cur_hex, body, hoisted_vb, 0);
    }
    if (body.empty()) return "";

    std::string vb = get_attr("viewbox") ? std::string(get_attr("viewbox")) : hoisted_vb;
    if (vb.empty()) {
        float w = get_attr("width") ? static_cast<float>(std::atof(get_attr("width"))) : 0.0f;
        float h = get_attr("height") ? static_cast<float>(std::atof(get_attr("height"))) : 0.0f;
        if (w > 0.0f && h > 0.0f) {
            char vbuf[64];
            std::snprintf(vbuf, sizeof(vbuf), "0 0 %.3g %.3g", w, h);
            vb = vbuf;
        } else {
            vb = "0 0 24 24";
        }
    }

    std::string xml = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"" + std::to_string(target_w) +
                      "\" height=\"" + std::to_string(target_h) + "\" viewBox=\"" + svg_xml_escape(vb) +
                      "\" color=\"" + cur_hex + "\"";
    bool has_fill = false, has_stroke = false, has_sw = false, has_lc = false, has_lj = false;
    for (const auto& kv : attrs()) {
        std::string ak = fix_svg_attr_name(kv.first);
        if (ak == "xmlns" || ak == "width" || ak == "height" || ak == "viewBox" || ak == "class" ||
            ak == "style" || ak == "id" || ak.rfind("aria-", 0) == 0 || ak.rfind("data-", 0) == 0) {
            continue;
        }
        if (ak == "fill") has_fill = true;
        else if (ak == "stroke") has_stroke = true;
        else if (ak == "stroke-width") has_sw = true;
        else if (ak == "stroke-linecap") has_lc = true;
        else if (ak == "stroke-linejoin") has_lj = true;
        std::string av = (ak == "fill" || ak == "stroke") ? resolve_svg_paint(kv.second, cur_hex) : kv.second;
        if (av.empty() && (ak == "fill" || ak == "stroke")) continue;
        xml += " " + ak + "=\"" + svg_xml_escape(av) + "\"";
    }
    if (!has_fill && !css().get_svg_fill().empty()) {
        std::string f = resolve_svg_paint(css().get_svg_fill(), cur_hex);
        if (!f.empty()) xml += " fill=\"" + svg_xml_escape(f) + "\"";
    }
    if (!has_stroke && !css().get_svg_stroke().empty()) {
        std::string s = resolve_svg_paint(css().get_svg_stroke(), cur_hex);
        if (!s.empty()) xml += " stroke=\"" + svg_xml_escape(s) + "\"";
    }
    if (!has_sw && css().get_svg_stroke_width().val() > 0.0f) {
        char buf[32];
        std::snprintf(buf, sizeof(buf), "%.3g", css().get_svg_stroke_width().val());
        xml += " stroke-width=\"";
        xml += buf;
        xml += "\"";
    }
    if (!has_lc && !css().get_svg_stroke_linecap().empty()) {
        xml += " stroke-linecap=\"" + svg_xml_escape(css().get_svg_stroke_linecap()) + "\"";
    }
    if (!has_lj && !css().get_svg_stroke_linejoin().empty()) {
        xml += " stroke-linejoin=\"" + svg_xml_escape(css().get_svg_stroke_linejoin()) + "\"";
    }
    xml += ">" + body + "</svg>";
    return xml;
}

void el_space_svg::draw(litehtml::uint_ptr hdc, litehtml::pixel_t x, litehtml::pixel_t y,
                        const litehtml::position* clip,
                        const std::shared_ptr<litehtml::render_item>& ri) {
    if (is_sprite_only()) return;
    html_tag::draw(hdc, x, y, clip, ri);
    if (!page_ || !page_->cb.draw_svg) return;

    litehtml::position pos = ri->pos();
    pos.x += x;
    pos.y += y;
    int px = static_cast<int>(std::round(pos.x.value()));
    int py = static_cast<int>(std::round(pos.y.value()));
    int pw = static_cast<int>(std::round(pos.width.value()));
    int ph = static_cast<int>(std::round(pos.height.value()));
    if (pw <= 0 || ph <= 0) return;

    std::string xml = build_svg_xml(pw, ph);
    if (xml.empty()) return;
    float op = page_->container ? page_->container->current_opacity() : 1.0f;
    page_->cb.draw_svg(page_->cb.user_data, xml.c_str(), static_cast<int>(xml.size()), px, py, pw, ph, op);

    // Overlay SVG <text> nodes using SpaceOS's native NotoSansCJK TextRenderer (zero extra crates!)
    float vb_x = 0.0f, vb_y = 0.0f, vb_w = static_cast<float>(pw), vb_h = static_cast<float>(ph);
    if (const char* vb = get_attr("viewbox")) {
        std::string s(vb);
        for (char& ch : s) if (ch == ',') ch = ' ';
        std::istringstream iss(s);
        float vx = 0, vy = 0, vw = 0, vh = 0;
        if ((iss >> vx >> vy >> vw >> vh) && vw > 0.0f && vh > 0.0f) {
            vb_x = vx; vb_y = vy; vb_w = vw; vb_h = vh;
        }
    }
    float sx = static_cast<float>(pw) / std::max(1.0f, vb_w);
    float sy = static_cast<float>(ph) / std::max(1.0f, vb_h);
    uint32_t root_col = web_color_to_argb(css().get_color());
    if ((root_col >> 24) == 0) root_col = 0xfff1f3f8u;
    for (const auto& ch : static_cast<const litehtml::element*>(this)->children()) {
        draw_svg_text_nodes(ch, page_, px, py, vb_x, vb_y, sx, sy, root_col, op, 0);
    }
}

std::shared_ptr<litehtml::render_item> el_space_svg::create_render_item(
    const std::shared_ptr<litehtml::render_item>& /*parent_ri*/) {
    return std::make_shared<litehtml::render_item_image>(shared_from_this());
}

// =========================================================================
// <details> & <summary>
// =========================================================================

el_space_details::el_space_details(const std::shared_ptr<litehtml::document>& doc, SpacePage* page)
    : litehtml::html_tag(doc), page_(page) {}

bool el_space_details::is_open() const {
    return get_attr("open") != nullptr;
}

void el_space_details::set_open(bool open, bool fire_event) {
    bool was_open = is_open();
    if (open) set_attr("open", "");
    else remove_attr("open");
    set_pseudo_class(litehtml::_open_, open);
    if (page_) {
        page_->restyle_needed = true;
        page_->mark_dirty(true, true);
        if (fire_event && was_open != open && page_->dom) {
            page_->dom->dispatch_ui_event(shared_from_this(), "toggle", false, false);
        }
    }
}

void el_space_details::compute_styles(bool recursive) {
    set_pseudo_class(litehtml::_open_, is_open());
    html_tag::compute_styles(recursive);
    if (!is_open()) {
        bool kept_summary = false;
        for (const auto& ch : children()) {
            if (!kept_summary && !ch->is_text() && ch->get_tagName() &&
                to_lower_ascii(ch->get_tagName()) == "summary") {
                kept_summary = true;
                continue;
            }
            ch->css().set_display(litehtml::display_none);
        }
    }
}

el_space_summary::el_space_summary(const std::shared_ptr<litehtml::document>& doc, SpacePage* page)
    : litehtml::html_tag(doc), page_(page) {}

void el_space_summary::on_click() {
    html_tag::on_click();
    auto cur = parent();
    while (cur) {
        if (auto* det = dynamic_cast<el_space_details*>(cur.get())) {
            det->set_open(!det->is_open(), true);
            return;
        }
        cur = cur->parent();
    }
}

// =========================================================================
// <dialog>
// =========================================================================

el_space_dialog::el_space_dialog(const std::shared_ptr<litehtml::document>& doc, SpacePage* page)
    : litehtml::html_tag(doc), page_(page) {}

bool el_space_dialog::is_open() const {
    return get_attr("open") != nullptr;
}

void el_space_dialog::show(bool modal) {
    modal_ = modal;
    set_attr("open", "");
    set_pseudo_class(litehtml::_open_, true);
    if (page_) {
        page_->restyle_needed = true;
        page_->mark_dirty(true, true);
    }
}

void el_space_dialog::close(const std::string& rv, bool has_rv) {
    bool was_open = is_open();
    if (has_rv) return_value_ = rv;
    modal_ = false;
    remove_attr("open");
    set_pseudo_class(litehtml::_open_, false);
    if (page_) {
        page_->restyle_needed = true;
        page_->mark_dirty(true, true);
        if (was_open && page_->dom) {
            page_->dom->dispatch_ui_event(shared_from_this(), "close", false, false);
        }
    }
}

void el_space_dialog::draw(litehtml::uint_ptr hdc, litehtml::pixel_t x, litehtml::pixel_t y,
                           const litehtml::position* clip,
                           const std::shared_ptr<litehtml::render_item>& ri) {
    if (!is_open()) return;
    if (modal_ && page_ && page_->cb.fill_rect) {
        page_->cb.fill_rect(page_->cb.user_data, 0, 0, page_->viewport_w, page_->viewport_h, 0x8c000000u, nullptr);
    }
    html_tag::draw(hdc, x, y, clip, ri);
}

} // namespace space
