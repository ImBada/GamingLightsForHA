//! Builds an in-memory DLGTEMPLATEEX so the settings window needs no resource script.
//! Coordinates are dialog units; Windows scales them with the font and the monitor DPI.

pub const WS_CHILD: u32 = 0x4000_0000;
pub const WS_VISIBLE: u32 = 0x1000_0000;
pub const WS_TABSTOP: u32 = 0x0001_0000;
pub const WS_GROUP: u32 = 0x0002_0000;
pub const WS_BORDER: u32 = 0x0080_0000;
pub const WS_VSCROLL: u32 = 0x0020_0000;
pub const WS_POPUP: u32 = 0x8000_0000;
pub const WS_CAPTION: u32 = 0x00C0_0000;
pub const WS_SYSMENU: u32 = 0x0008_0000;
pub const WS_MINIMIZEBOX: u32 = 0x0002_0000;
pub const WS_EX_APPWINDOW: u32 = 0x0004_0000;
pub const DS_SETFONT: u32 = 0x40;
pub const DS_MODALFRAME: u32 = 0x80;
pub const DS_CENTER: u32 = 0x800;

pub const BS_PUSHBUTTON: u32 = 0x0;
pub const BS_DEFPUSHBUTTON: u32 = 0x1;
pub const BS_AUTOCHECKBOX: u32 = 0x3;
pub const BS_GROUPBOX: u32 = 0x7;
pub const ES_AUTOHSCROLL: u32 = 0x80;
pub const ES_PASSWORD: u32 = 0x20;
pub const SS_LEFT: u32 = 0x0;
pub const SS_RIGHT: u32 = 0x2;
pub const SS_OWNERDRAW: u32 = 0xD;
pub const SS_ENDELLIPSIS: u32 = 0x4000;
pub const SS_CENTERIMAGE: u32 = 0x200;
pub const CBS_DROPDOWNLIST: u32 = 0x3;
pub const TBS_NOTICKS: u32 = 0x10;
pub const TBS_BOTH: u32 = 0x8;

#[derive(Clone, Copy)]
pub enum Class {
    Button,
    Edit,
    Static,
    ComboBox,
    Trackbar,
}

pub struct Template {
    words: Vec<u16>,
    count_at: usize,
}

impl Template {
    pub fn new(title: &str, style: u32, ex_style: u32, size: (i16, i16), font: &str, point_size: u16) -> Self {
        let mut t = Template { words: Vec::with_capacity(4096), count_at: 0 };
        t.words.extend([1, 0xFFFF]); // dlgVer, signature
        t.dword(0); // helpID
        t.dword(ex_style);
        t.dword(style | DS_SETFONT);
        t.count_at = t.words.len();
        t.words.push(0); // cDlgItems
        t.words.extend([0, 0, size.0 as u16, size.1 as u16]);
        t.words.push(0); // no menu
        t.words.push(0); // default dialog class
        t.text(title);
        t.words.push(point_size);
        t.words.push(400); // FW_NORMAL
        t.words.push(0x0100); // italic = 0, charset = DEFAULT_CHARSET
        t.text(font);
        t
    }

    fn dword(&mut self, v: u32) {
        self.words.extend([v as u16, (v >> 16) as u16]);
    }

    fn text(&mut self, s: &str) {
        self.words.extend(s.encode_utf16());
        self.words.push(0);
    }

    /// Adds a control; `WS_CHILD | WS_VISIBLE` are implied.
    pub fn add(&mut self, class: Class, text: &str, id: u16, style: u32, rect: (i16, i16, i16, i16)) {
        if self.words.len() % 2 == 1 {
            self.words.push(0); // DWORD alignment
        }
        self.dword(0); // helpID
        self.dword(0); // exStyle
        self.dword(style | WS_CHILD | WS_VISIBLE);
        self.words.extend([rect.0 as u16, rect.1 as u16, rect.2 as u16, rect.3 as u16]);
        self.dword(id as u32);
        match class {
            Class::Button => self.words.extend([0xFFFF, 0x0080]),
            Class::Edit => self.words.extend([0xFFFF, 0x0081]),
            Class::Static => self.words.extend([0xFFFF, 0x0082]),
            Class::ComboBox => self.words.extend([0xFFFF, 0x0085]),
            Class::Trackbar => self.text("msctls_trackbar32"),
        }
        self.text(text);
        self.words.push(0); // no creation data
        self.words[self.count_at] += 1;
    }

    /// The finished template, DWORD aligned as CreateDialogIndirect requires.
    pub fn build(&self) -> Vec<u32> {
        let mut out = vec![0u32; self.words.len().div_ceil(2)];
        for (i, w) in self.words.iter().enumerate() {
            out[i / 2] |= (*w as u32) << (16 * (i % 2));
        }
        out
    }
}
