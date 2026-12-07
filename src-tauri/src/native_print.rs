use std::{
    ffi::{c_char, c_void},
    mem::{size_of, zeroed},
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::{copy_nonoverlapping, null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

use tauri::{
    async_runtime::{channel, Sender},
    ipc::{InvokeBody, Request, Response},
    Manager, State, WebviewWindow,
};
use windows_sys::Win32::{
    Foundation::{FreeLibrary, GlobalFree, HGLOBAL, HMODULE, HWND},
    Graphics::Gdi::{
        DeleteDC, GetDeviceCaps, HDC, HORZRES, LOGPIXELSX, LOGPIXELSY, PHYSICALHEIGHT,
        PHYSICALOFFSETX, PHYSICALOFFSETY, PHYSICALWIDTH, VERTRES,
    },
    Storage::Xps::{AbortDoc, EndDoc, EndPage, StartDocW, StartPage, DOCINFOW},
    System::{
        LibraryLoader::{
            GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        },
        Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE},
        Ole::{OleInitialize, OleUninitialize},
    },
    UI::Controls::Dialogs::{
        PrintDlgExW, PD_CURRENTPAGE, PD_NOSELECTION, PD_PAGENUMS, PD_PRINTTOFILE, PD_RESULT_PRINT,
        PD_RETURNDC, PD_USEDEVMODECOPIESANDCOLLATE, PRINTDLGEXW, PRINTPAGERANGE, START_PAGE_GENERAL,
    },
};

type PrintResult = Result<(), String>;
type PreviewResult = Result<Vec<u8>, String>;
const MAX_RANGES: usize = 64;

enum PrintRequest {
    Prepare(Vec<u8>, Sender<PrintResult>),
    Preview(u32, Sender<PreviewResult>),
    Settings(Vec<PageRange>, Sender<Result<Option<PrintSelection>, String>>),
    Submit(Vec<PageRange>, Sender<PrintResult>),
}

struct ActiveJob {
    id: u32,
    input: Option<mpsc::Sender<PrintRequest>>,
    cancelled: Arc<AtomicBool>,
    finished: Vec<Sender<()>>,
}

#[derive(Default)]
pub struct NativePrintState {
    next_id: AtomicU32,
    active: Arc<Mutex<Option<ActiveJob>>>,
}

struct JobLease(Arc<Mutex<Option<ActiveJob>>>);
impl Drop for JobLease {
    fn drop(&mut self) {
        if let Some(job) = self.0.lock().unwrap().take() {
            for listener in job.finished {
                let _ = listener.try_send(());
            }
        }
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrintSelection {
    id: u32,
    ranges: Vec<PageRange>,
    paper_width_mm: f64,
    paper_height_mm: f64,
}

impl PrintSelection {
    fn new(id: u32, ranges: Vec<PageRange>, paper: &Paper) -> Self {
        let [paper_width_mm, paper_height_mm] = paper.millimetres();
        Self { id, ranges, paper_width_mm, paper_height_mm }
    }
}

/// Keeps the device context and the PDFium document on the same worker until
/// the user confirms the preview or cancels.
#[tauri::command]
pub async fn choose_native_print(
    window: WebviewWindow,
    state: State<'_, NativePrintState>,
    page_count: u32,
    current_page: u32,
    title: String,
) -> Result<Option<PrintSelection>, String> {
    if page_count == 0 || page_count > i32::MAX as u32
        || current_page == 0 || current_page > page_count
        || title.len() > 1024 || title.contains('\0')
    {
        return Err("Invalid print document metadata".into());
    }
    let owner = window.hwnd().map_err(|e| e.to_string())?.0 as usize;
    let runtime = window.path().resource_dir().map_err(|e| e.to_string())?
        .join("pdfium-runtime").join("bin").join("pdfium.dll");
    let (send_request, requests) = mpsc::channel::<PrintRequest>();
    let (dialog_result, mut selection) = channel(1);
    let id = state.next_id.fetch_add(1, Relaxed);
    let cancelled = Arc::new(AtomicBool::new(false));
    {
        let mut active = state.active.lock().unwrap();
        if active.is_some() {
            return Err("A print job is already active".into());
        }
        *active = Some(ActiveJob {
            id, input: Some(send_request), cancelled: Arc::clone(&cancelled), finished: Vec::new(),
        });
    }
    let lease = JobLease(Arc::clone(&state.active));
    std::thread::Builder::new().name("openpdf-print".into()).spawn(move || {
        // Keep the owner alive, and initialize COM on the thread showing the dialog.
        let _owner_window = window;
        let printer = Apartment::enter().and_then(|com| {
            choose_printer(owner as HWND, page_count, current_page, None)
                .map(|printer| printer.map(|printer| (com, printer)))
        });
        match printer {
            Ok(Some((_com, printer))) => {
                match Paper::from_dc(printer.dc.0) {
                    Ok(paper) => {
                        let selection = PrintSelection::new(id, printer.pages.clone(), &paper);
                        if dialog_result.blocking_send(Ok(Some(selection))).is_ok() {
                            let job = PrintJob { id, owner: owner as HWND, current_page, printer, paper };
                            job.run(&runtime, &title, requests, &cancelled, lease);
                        }
                    }
                    Err(error) => {
                        drop(lease);
                        let _ = dialog_result.blocking_send(Err(error));
                    }
                }
            }
            Ok(None) => {
                drop(lease);
                let _ = dialog_result.blocking_send(Ok(None));
            }
            Err(error) => {
                drop(lease);
                let _ = dialog_result.blocking_send(Err(error));
            }
        }
    }).map_err(|error| format!("Could not start the Windows print worker: {error}"))?;
    selection.recv().await.ok_or_else(|| "Print dialog closed unexpectedly".to_string())?
}

#[tauri::command]
pub async fn prepare_native_print(request: Request<'_>, state: State<'_, NativePrintState>) -> PrintResult {
    let id = request.headers().get("x-print-job")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or("Missing print job ID")?;
    let InvokeBody::Raw(bytes) = request.body() else {
        return Err("Expected binary PDF data".into());
    };
    let (result, mut completed) = channel(1);
    send_request(&state, id, PrintRequest::Prepare(bytes.clone(), result), false)?;
    completed.recv().await.ok_or_else(|| "Native printing stopped unexpectedly".to_string())?
}

#[tauri::command]
pub async fn preview_native_print(id: u32, page: u32, state: State<'_, NativePrintState>) -> Result<Response, String> {
    let (result, mut completed) = channel(1);
    send_request(&state, id, PrintRequest::Preview(page, result), false)?;
    completed.recv().await.ok_or_else(|| "Native printing stopped unexpectedly".to_string())?
        .map(Response::new)
}

#[tauri::command]
pub async fn change_native_print_settings(
    id: u32,
    ranges: Vec<PageRange>,
    state: State<'_, NativePrintState>,
) -> Result<Option<PrintSelection>, String> {
    let (result, mut completed) = channel(1);
    send_request(&state, id, PrintRequest::Settings(ranges, result), false)?;
    completed.recv().await.ok_or_else(|| "Native printing stopped unexpectedly".to_string())?
}

#[tauri::command]
pub async fn submit_native_print(id: u32, ranges: Vec<PageRange>, state: State<'_, NativePrintState>) -> PrintResult {
    let (result, mut completed) = channel(1);
    send_request(&state, id, PrintRequest::Submit(ranges, result), true)?;
    completed.recv().await.ok_or_else(|| "Native printing stopped unexpectedly".to_string())?
}

fn send_request(state: &NativePrintState, id: u32, request: PrintRequest, last: bool) -> PrintResult {
    let sender = state.active.lock().unwrap().as_mut()
        .filter(|job| job.id == id)
        .and_then(|job| if last { job.input.take() } else { job.input.clone() })
        .ok_or("Print job has expired or was cancelled")?;
    sender.send(request).map_err(|_| "Print job has expired or was cancelled".into())
}

struct PrintJob {
    id: u32,
    owner: HWND,
    current_page: u32,
    printer: Printer,
    paper: Paper,
}

impl PrintJob {
    fn change_settings(&mut self, ranges: Vec<PageRange>) -> Result<Option<PrintSelection>, String> {
        let count = self.printer.source_pages;
        let ranges = normalize_ranges(ranges, count)?;
        let Some(printer) = choose_printer(self.owner, count, self.current_page, Some((&self.printer, &ranges)))? else {
            return Ok(None);
        };
        let paper = Paper::from_dc(printer.dc.0)?;
        let selection = PrintSelection::new(self.id, printer.pages.clone(), &paper);
        self.printer = printer;
        self.paper = paper;
        Ok(Some(selection))
    }

    fn run(
        mut self, runtime: &Path, title: &str, requests: mpsc::Receiver<PrintRequest>,
        cancelled: &AtomicBool, lease: JobLease,
    ) {
        let timeout = Duration::from_secs(300);
        let Ok(PrintRequest::Prepare(bytes, ready)) = requests.recv_timeout(timeout) else { return };
        let api = match Pdfium::load(runtime) {
            Ok(api) => api,
            Err(error) => { let _ = ready.blocking_send(Err(error)); return; }
        };
        let pdf = match api.open(&bytes).and_then(|pdf| {
            pdf.validate_page_count(self.printer.source_pages)?;
            Ok(pdf)
        }) {
            Ok(pdf) => pdf,
            Err(error) => { let _ = ready.blocking_send(Err(error)); return; }
        };
        if ready.blocking_send(Ok(())).is_err() { return; }
        while let Ok(request) = requests.recv() {
            if cancelled.load(Relaxed) {
                return;
            }
            match request {
                PrintRequest::Preview(page, result) => {
                    let image = if (1..=self.printer.source_pages).contains(&page) {
                        self.paper.preview(&pdf, page)
                    } else {
                        Err("Invalid preview page".into())
                    };
                    let _ = result.blocking_send(image);
                }
                PrintRequest::Settings(ranges, result) => {
                    let settings = self.change_settings(ranges);
                    let _ = result.blocking_send(settings);
                }
                PrintRequest::Submit(ranges, result) => {
                    drop(pdf);
                    let printed = normalize_ranges(ranges, self.printer.source_pages).and_then(|ranges| {
                        let original = api.open(&bytes)?;
                        self.printer.print(&original, &self.paper, &ranges, title, cancelled)
                    });
                    drop(api);
                    drop(self);
                    drop(lease);
                    let _ = result.blocking_send(printed);
                    return;
                }
                PrintRequest::Prepare(_, result) => {
                    let _ = result.blocking_send(Err("The print snapshot is already prepared".into()));
                }
            }
        }
    }
}

#[tauri::command]
pub async fn cancel_native_print(id: u32, state: State<'_, NativePrintState>) -> PrintResult {
    let (finished, mut completed) = channel(1);
    {
        let mut active = state.active.lock().unwrap();
        let Some(job) = active.as_mut().filter(|job| job.id == id) else { return Ok(()) };
        job.cancelled.store(true, Relaxed);
        job.input.take();
        job.finished.push(finished);
    }
    let _ = completed.recv().await;
    Ok(())
}

struct Apartment;
impl Apartment {
    fn enter() -> Result<Self, String> {
        let result = unsafe { OleInitialize(null()) };
        if result < 0 {
            return Err(format!("Cannot initialize Windows print dialog (HRESULT 0x{result:08x})"));
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct PageRange { first: u32, last: u32 }

fn page_ranges(flags: u32, count: u32, current: u32, ranges: &[PRINTPAGERANGE]) -> Result<Vec<PageRange>, String> {
    if flags & PD_CURRENTPAGE != 0 {
        return Ok(vec![PageRange { first: current, last: current }]);
    }
    if flags & PD_PAGENUMS == 0 {
        return Ok(vec![PageRange { first: 1, last: count }]);
    }
    normalize_ranges(ranges.iter().map(|r| PageRange {
        first: r.nFromPage,
        last: r.nToPage,
    }).collect(), count)
}

fn normalize_ranges(mut selected: Vec<PageRange>, count: u32) -> Result<Vec<PageRange>, String> {
    if selected.is_empty() || selected.len() > MAX_RANGES ||
        selected.iter().any(|r| r.first == 0 || r.first > r.last || r.last > count)
    {
        return Err("Invalid print range".into());
    }
    selected.sort_unstable_by_key(|range| range.first);
    let mut merged: Vec<PageRange> = Vec::with_capacity(selected.len());
    for range in selected {
        if let Some(last) = merged.last_mut().filter(|last| range.first <= last.last.saturating_add(1)) {
            last.last = last.last.max(range.last);
        } else {
            merged.push(range);
        }
    }
    Ok(merged)
}

struct PrinterContext(HDC);
impl Drop for PrinterContext {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { DeleteDC(self.0) };
        }
    }
}

struct Printer {
    dc: PrinterContext,
    pages: Vec<PageRange>,
    source_pages: u32,
    to_file: bool,
    dev_mode: GlobalBlock,
    dev_names: GlobalBlock,
}

struct GlobalBlock(HGLOBAL);

impl GlobalBlock {
    fn duplicate(&self) -> Result<Self, String> {
        if self.0.is_null() {
            return Ok(Self(null_mut()));
        }
        let size = unsafe { GlobalSize(self.0) };
        let copy = Self(unsafe { GlobalAlloc(GMEM_MOVEABLE, size) });
        if size == 0 || copy.0.is_null() {
            return Err(win_error("Could not allocate printer settings"));
        }
        let destination = unsafe { GlobalLock(copy.0) };
        if destination.is_null() {
            return Err(win_error("Could not lock the new printer settings"));
        }
        let source = unsafe { GlobalLock(self.0) };
        let result = if source.is_null() {
            Err(win_error("Could not read the previous printer settings"))
        } else {
            unsafe {
                copy_nonoverlapping(source.cast::<u8>(), destination.cast(), size);
                GlobalUnlock(self.0);
            }
            Ok(())
        };
        unsafe { GlobalUnlock(copy.0) };
        result.map(|()| copy)
    }

    fn into_raw(self) -> HGLOBAL {
        let handle = self.0;
        std::mem::forget(self);
        handle
    }
}

impl Drop for GlobalBlock {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GlobalFree(self.0) };
        }
    }
}

fn choose_printer(
    owner: HWND, count: u32, current: u32, previous: Option<(&Printer, &[PageRange])>,
) -> Result<Option<Printer>, String> {
    // SAFETY: the dialog and range buffer live through the call. Windows fills
    // the printer handles, which we release even if the user cancels.
    let mut entries = [PRINTPAGERANGE { nFromPage: 0, nToPage: 0 }; MAX_RANGES];
    let mut dialog: PRINTDLGEXW = unsafe { zeroed() };
    dialog.lStructSize = size_of::<PRINTDLGEXW>() as u32;
    dialog.hwndOwner = owner;
    dialog.Flags = PD_RETURNDC | PD_NOSELECTION | PD_USEDEVMODECOPIESANDCOLLATE;
    if let Some((printer, requested)) = previous {
        // The dialog can replace or modify these handles, including on cancel.
        // Give it copies so cancellation preserves the current printer and paper.
        let dev_mode = printer.dev_mode.duplicate()?;
        let dev_names = printer.dev_names.duplicate()?;
        dialog.hDevMode = dev_mode.into_raw();
        dialog.hDevNames = dev_names.into_raw();
        if printer.to_file {
            dialog.Flags |= PD_PRINTTOFILE;
        }
        dialog.Flags |= PD_PAGENUMS;
        dialog.nPageRanges = requested.len() as u32;
        for (entry, range) in entries.iter_mut().zip(requested) {
            entry.nFromPage = range.first;
            entry.nToPage = range.last;
        }
    }
    dialog.nMaxPageRanges = entries.len() as u32;
    dialog.lpPageRanges = entries.as_mut_ptr();
    dialog.nMinPage = 1;
    dialog.nMaxPage = count;
    dialog.nCopies = 1;
    dialog.nStartPage = START_PAGE_GENERAL;
    let status = unsafe { PrintDlgExW(&mut dialog) };
    let dc = PrinterContext(dialog.hDC);
    let dev_mode = GlobalBlock(dialog.hDevMode);
    let dev_names = GlobalBlock(dialog.hDevNames);
    if status < 0 {
        return Err(format!("Windows print dialog failed (HRESULT 0x{status:08x})"));
    }
    if dialog.dwResultAction != PD_RESULT_PRINT {
        return Ok(None);
    }
    if dc.0.is_null() {
        return Err("Windows did not return a printer device context".into());
    }
    let selected = entries.get(..dialog.nPageRanges as usize).ok_or("Too many print ranges")?;
    Ok(Some(Printer {
        dc,
        pages: page_ranges(dialog.Flags, count, current, selected)?,
        source_pages: count,
        to_file: dialog.Flags & PD_PRINTTOFILE != 0,
        dev_mode,
        dev_names,
    }))
}

struct SpoolJob(HDC, bool);
impl Drop for SpoolJob {
    fn drop(&mut self) {
        if !self.1 {
            unsafe { AbortDoc(self.0) };
        }
    }
}

struct Paper {
    printable: [i32; 4], // width, height, dpi_x, dpi_y
    sheet: [i32; 2],
    offset: [i32; 2],
}

impl Paper {
    fn from_dc(dc: HDC) -> Result<Self, String> {
        let cap = |index: u32| unsafe { GetDeviceCaps(dc, index as i32) };
        let printable = [HORZRES, VERTRES, LOGPIXELSX, LOGPIXELSY].map(cap);
        if printable.iter().any(|value| *value <= 0) {
            return Err("Windows did not report the printer's page dimensions".into());
        }
        let offset = [PHYSICALOFFSETX, PHYSICALOFFSETY].map(cap).map(|value| value.max(0));
        let sheet = [
            cap(PHYSICALWIDTH).max(printable[0].saturating_add(offset[0])),
            cap(PHYSICALHEIGHT).max(printable[1].saturating_add(offset[1])),
        ];
        Ok(Self { printable, sheet, offset })
    }

    fn millimetres(&self) -> [f64; 2] {
        [
            f64::from(self.sheet[0]) * 25.4 / f64::from(self.printable[2]),
            f64::from(self.sheet[1]) * 25.4 / f64::from(self.printable[3]),
        ]
    }

    fn preview_layout(&self, page: [f64; 2]) -> Result<([i32; 2], [i32; 5]), String> {
        let [mm_w, mm_h] = self.millimetres();
        let scale = 960.0 / mm_w.max(mm_h);
        let width = (mm_w * scale).round().max(1.0) as i32;
        let height = (mm_h * scale).round().max(1.0) as i32;
        let sx = f64::from(width) / f64::from(self.sheet[0]);
        let sy = f64::from(height) / f64::from(self.sheet[1]);
        let [x, y, w, h, rotation] = fit_page(page, self.printable)?;
        let x = (f64::from(x + self.offset[0]) * sx).round() as i32;
        let y = (f64::from(y + self.offset[1]) * sy).round() as i32;
        let w = (f64::from(w) * sx).round().max(1.0) as i32;
        let h = (f64::from(h) * sy).round().max(1.0) as i32;
        Ok(([width, height], [x, y, w, h, rotation]))
    }

    fn preview(&self, pdf: &Pdf<'_>, page_number: u32) -> PreviewResult {
        let page = pdf.print_page(page_number)?;
        let ([width, height], [x, y, w, h, rotation]) = self.preview_layout(page.size())?;
        let mut pixels = vec![255u8; width as usize * height as usize * 4];
        let api = pdf.api;
        let bitmap = unsafe {
            (api.create_bitmap)(width, height, FPDF_BITMAP_BGRX, pixels.as_mut_ptr().cast(), width * 4)
        };
        if bitmap.is_null() {
            return Err("PDFium could not create the print preview bitmap".into());
        }
        unsafe {
            (api.render_bitmap)(bitmap, page.handle, x, y, w, h, rotation, FPDF_PRINTING);
            (api.destroy_bitmap)(bitmap);
        }
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        let mut output = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut output, width as u32, height as u32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().map_err(|error| error.to_string())?;
            writer.write_image_data(&pixels).map_err(|error| error.to_string())?;
        }
        Ok(output)
    }
}

impl Printer {
    fn print(&self, pdf: &Pdf<'_>, paper: &Paper, pages: &[PageRange], title: &str, cancelled: &AtomicBool) -> PrintResult {
        let dc = self.dc.0;
        let device = paper.printable;
        let title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
        let file_port = [70u16, 73, 76, 69, 58, 0]; // FILE:
        let info = DOCINFOW {
            cbSize: size_of::<DOCINFOW>() as i32,
            lpszDocName: title.as_ptr(),
            lpszOutput: if self.to_file { file_port.as_ptr() } else { null() },
            lpszDatatype: null(),
            fwType: 0,
        };
        if cancelled.load(Relaxed) {
            return Ok(());
        }
        if unsafe { StartDocW(dc, &info) } <= 0 {
            return Err(win_error("Could not start the print job"));
        }
        let mut job = SpoolJob(dc, false);
        for page_number in pages.iter().flat_map(|range| range.first..=range.last) {
            if cancelled.load(Relaxed) {
                return Ok(());
            }
            let page = pdf.print_page(page_number)?;
            let [x, y, width, height, rotation] = fit_page(page.size(), device)?;
            if unsafe { StartPage(dc) } <= 0 {
                return Err(win_error("Could not start a print page"));
            }
            if unsafe { (pdf.api.render_page)(dc, page.handle, x, y, width, height, rotation, FPDF_PRINTING) } == 0 {
                return Err(format!("PDFium could not render page {page_number}"));
            }
            if unsafe { EndPage(dc) } <= 0 {
                return Err(win_error("Could not finish a print page"));
            }
        }
        if !cancelled.load(Relaxed) {
            if unsafe { EndDoc(dc) } <= 0 {
                return Err(win_error("Could not submit the print job"));
            }
            job.1 = true;
        }
        Ok(())
    }
}

fn fit_page(page: [f64; 2], device: [i32; 4]) -> Result<[i32; 5], String> {
    if page.iter().any(|v| !v.is_finite() || *v <= 0.0) || device.iter().any(|v| *v <= 0) {
        return Err("Invalid PDF page size or printable area".into());
    }
    let [width, height, dpi_x, dpi_y] = device.map(f64::from);
    let [page_w, page_h] = page;
    let fit = |w: f64, h: f64| (width / (w * dpi_x)).min(height / (h * dpi_y));
    let straight = fit(page_w, page_h);
    let turned = fit(page_h, page_w);
    let (w, h, scale, rotation) = if turned > straight {
        (page_h, page_w, turned, 1)
    } else {
        (page_w, page_h, straight, 0)
    };
    let w = (w * dpi_x * scale).round().clamp(1.0, width) as i32;
    let h = (h * dpi_y * scale).round().clamp(1.0, height) as i32;
    Ok([(device[0] - w) / 2, (device[1] - h) / 2, w, h, rotation])
}

fn win_error(message: &str) -> String {
    format!("{message}: {}", std::io::Error::last_os_error())
}

struct Module(HMODULE);
impl Drop for Module {
    fn drop(&mut self) {
        unsafe { FreeLibrary(self.0) };
    }
}

type PdfHandle = *mut c_void;
type Close = unsafe extern "system" fn(PdfHandle);
// Values from the pinned PDFium build's fpdf_flatten.h and fpdfview.h.
const FLAT_PRINT: i32 = 1;
const FLATTEN_FAIL: i32 = 0;
const FLATTEN_SUCCESS: i32 = 1;
const FPDF_PRINTING: i32 = 0x800;
const FPDF_BITMAP_BGRX: i32 = 3;

struct Pdfium {
    _module: Module,
    destroy: unsafe extern "system" fn(),
    open: unsafe extern "system" fn(*const c_void, usize, *const c_char) -> PdfHandle,
    close_document: Close,
    page_count: unsafe extern "system" fn(PdfHandle) -> i32,
    load_page: unsafe extern "system" fn(PdfHandle, i32) -> PdfHandle,
    close_page: Close,
    page_width: unsafe extern "system" fn(PdfHandle) -> f32,
    page_height: unsafe extern "system" fn(PdfHandle) -> f32,
    flatten_page: unsafe extern "system" fn(PdfHandle, i32) -> i32,
    render_page: unsafe extern "system" fn(HDC, PdfHandle, i32, i32, i32, i32, i32, i32) -> i32,
    create_bitmap: unsafe extern "system" fn(i32, i32, i32, *mut c_void, i32) -> PdfHandle,
    render_bitmap: unsafe extern "system" fn(PdfHandle, PdfHandle, i32, i32, i32, i32, i32, i32),
    destroy_bitmap: Close,
}

impl Pdfium {
    fn load(path: &Path) -> Result<Self, String> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // The application supplies an absolute path to the pinned packaged DLL.
        let handle = unsafe {
            LoadLibraryExW(wide.as_ptr(), null_mut(),
                LOAD_LIBRARY_SEARCH_DEFAULT_DIRS | LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR)
        };
        if handle.is_null() {
            return Err(win_error("Could not load the bundled PDFium"));
        }
        let module = Module(handle);
        macro_rules! symbol {
            ($name:literal) => {{
                let entry = unsafe { GetProcAddress(handle, concat!($name, "\0").as_ptr()) }
                    .ok_or(concat!("Bundled PDFium is missing ", $name))?;
                // SAFETY: signatures are from the headers of the pinned x64 PDFium build.
                unsafe { std::mem::transmute(entry) }
            }};
        }
        let init: unsafe extern "system" fn() = symbol!("FPDF_InitLibrary");
        let api = Self {
            _module: module,
            destroy: symbol!("FPDF_DestroyLibrary"),
            open: symbol!("FPDF_LoadMemDocument64"),
            close_document: symbol!("FPDF_CloseDocument"),
            page_count: symbol!("FPDF_GetPageCount"),
            load_page: symbol!("FPDF_LoadPage"),
            close_page: symbol!("FPDF_ClosePage"),
            page_width: symbol!("FPDF_GetPageWidthF"),
            page_height: symbol!("FPDF_GetPageHeightF"),
            flatten_page: symbol!("FPDFPage_Flatten"),
            render_page: symbol!("FPDF_RenderPage"),
            create_bitmap: symbol!("FPDFBitmap_CreateEx"),
            render_bitmap: symbol!("FPDF_RenderPageBitmap"),
            destroy_bitmap: symbol!("FPDFBitmap_Destroy"),
        };
        unsafe { init() };
        Ok(api)
    }

    fn open<'a>(&'a self, bytes: &'a [u8]) -> Result<Pdf<'a>, String> {
        // PDFium borrows the buffer until the document closes.
        let handle = unsafe { (self.open)(bytes.as_ptr().cast(), bytes.len(), null()) };
        if handle.is_null() {
            return Err("PDFium could not open the print snapshot".into());
        }
        Ok(Pdf { handle, api: self, _bytes: bytes })
    }
}
impl Drop for Pdfium {
    fn drop(&mut self) {
        unsafe { (self.destroy)() };
    }
}

struct Pdf<'a> { handle: PdfHandle, api: &'a Pdfium, _bytes: &'a [u8] }
impl Pdf<'_> {
    fn validate_page_count(&self, expected: u32) -> PrintResult {
        if unsafe { (self.api.page_count)(self.handle) } != expected as i32 {
            return Err("Print snapshot has a different page count".into());
        }
        Ok(())
    }

    fn print_page(&self, page_number: u32) -> Result<PdfPage<'_>, String> {
        let index = (page_number - 1) as i32;
        let page = self.page(index)?;
        match unsafe { (self.api.flatten_page)(page.handle, FLAT_PRINT) } {
            FLATTEN_FAIL => Err(format!("PDFium could not flatten page {page_number} for printing")),
            FLATTEN_SUCCESS => {
                // Changes to the page objects are visible after reopening the page.
                drop(page);
                self.page(index)
            }
            _ => Ok(page),
        }
    }

    fn page(&self, index: i32) -> Result<PdfPage<'_>, String> {
        let handle = unsafe { (self.api.load_page)(self.handle, index) };
        if handle.is_null() {
            return Err(format!("PDFium could not load page {}", index + 1));
        }
        Ok(PdfPage { handle, api: self.api })
    }
}
impl Drop for Pdf<'_> {
    fn drop(&mut self) {
        unsafe { (self.api.close_document)(self.handle) };
    }
}

struct PdfPage<'a> { handle: PdfHandle, api: &'a Pdfium }
impl PdfPage<'_> {
    fn size(&self) -> [f64; 2] {
        unsafe { [(self.api.page_width)(self.handle).into(), (self.api.page_height)(self.handle).into()] }
    }
}
impl Drop for PdfPage<'_> {
    fn drop(&mut self) {
        unsafe { (self.api.close_page)(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the isolated GitHub Actions PDF printer"]
    fn ci_spools_only_the_selected_pages() {
        use windows_sys::Win32::Graphics::Gdi::CreateDCW;

        assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        let directory = std::path::PathBuf::from(std::env::var_os("OPENPDF_CI_PRINT_DIR").unwrap());
        let bytes = std::fs::read(directory.join("snapshot.pdf")).unwrap();
        let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("pdfium-runtime/bin/pdfium.dll");
        // A runner-local queue writes straight to a file port. There is no
        // default-printer lookup or interactive output-file prompt in this test.
        let name: Vec<u16> = "OpenPDF CI PDF".encode_utf16().chain(Some(0)).collect();
        let dc = PrinterContext(unsafe { CreateDCW(null(), name.as_ptr(), null(), null()) });
        assert!(!dc.0.is_null(), "{}", win_error("Could not open the CI PDF printer"));
        let ranges = [
            PRINTPAGERANGE { nFromPage: 190, nToPage: 190 },
            PRINTPAGERANGE { nFromPage: 15, nToPage: 15 },
        ];
        let printer = Printer {
            dc,
            pages: page_ranges(PD_PAGENUMS, 200, 1, &ranges).unwrap(),
            source_pages: 200,
            to_file: false,
            dev_mode: GlobalBlock(null_mut()),
            dev_names: GlobalBlock(null_mut()),
        };
        let paper = Paper::from_dc(printer.dc.0).unwrap();
        let pages = printer.pages.clone();
        let job = PrintJob { id: 1, owner: null_mut(), current_page: 1, printer, paper };
        let (send, requests) = mpsc::channel();
        let (prepared, mut prepared_result) = channel(1);
        send.send(PrintRequest::Prepare(bytes, prepared)).unwrap();
        let (preview, mut preview_result) = channel(1);
        send.send(PrintRequest::Preview(15, preview)).unwrap();
        let (printed, mut printed_result) = channel(1);
        send.send(PrintRequest::Submit(pages, printed)).unwrap();
        job.run(&runtime, "OpenPDF CI smoke test", requests, &AtomicBool::new(false), JobLease(Arc::default()));
        prepared_result.blocking_recv().unwrap().unwrap();
        let preview = preview_result.blocking_recv().unwrap().unwrap();
        let mut image = png::Decoder::new(std::io::Cursor::new(preview)).read_info().unwrap();
        let mut pixels = vec![0; image.output_buffer_size().unwrap()];
        let info = image.next_frame(&mut pixels).unwrap();
        let has_color = |matches: fn(u8, u8, u8) -> bool| {
            pixels[..info.buffer_size()].chunks_exact(4)
                .filter(|p| matches(p[0], p[1], p[2])).count() > 100
        };
        assert!(has_color(|r, g, b| r < 85 && g > 110 && b > 135), "preview must show source page 15");
        assert!(has_color(|r, g, b| r > 140 && g < 85 && b > 115), "preview must show its printable annotation");
        printed_result.blocking_recv().unwrap().unwrap();
    }

    #[test]
    fn normalizes_ranges_and_keeps_original_page_numbers() {
        let requested = [
            PRINTPAGERANGE { nFromPage: 190, nToPage: 190 },
            PRINTPAGERANGE { nFromPage: 15, nToPage: 17 },
            PRINTPAGERANGE { nFromPage: 16, nToPage: 16 },
        ];
        let pages = page_ranges(PD_PAGENUMS, 200, 28, &requested).unwrap();
        assert_eq!(pages, vec![PageRange { first: 15, last: 17 }, PageRange { first: 190, last: 190 }]);
        assert_eq!(page_ranges(PD_CURRENTPAGE, 200, 28, &[]).unwrap(), vec![PageRange { first: 28, last: 28 }]);
        assert_eq!(page_ranges(0, 200, 28, &[]).unwrap(), vec![PageRange { first: 1, last: 200 }]);
        assert!(page_ranges(PD_PAGENUMS, 100, 28, &requested).is_err());
    }

    #[test]
    fn fits_landscape_and_preserves_physical_aspect_ratio() {
        assert_eq!(fit_page([600.0, 300.0], [600, 1200, 300, 600]).unwrap(), [0, 300, 600, 600, 0]);
        assert_eq!(fit_page([800.0, 400.0], [600, 1000, 300, 300]).unwrap(), [50, 0, 500, 1000, 1]);
        assert!(fit_page([600.0, 400.0], [0, 1000, 300, 300]).is_err());
    }

    #[test]
    fn preview_accounts_for_printer_margins_and_unequal_dpi() {
        let paper = Paper { printable: [600, 1200, 300, 600], sheet: [660, 1320], offset: [30, 60] };
        assert!(paper.millimetres().into_iter().all(|mm| (mm - 55.88).abs() < 0.001));
        assert_eq!(paper.preview_layout([600.0, 300.0]).unwrap(), ([960, 960], [44, 262, 873, 436, 0]));
    }

    #[test]
    fn bundled_pdfium_renders_page_content_inside_the_preview_sheet() {
        let drawing = "1 0 0 rg 40 70 120 40 re f\n";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 400] /Contents 4 0 R >>".to_string(),
            format!("<< /Length {} >>\nstream\n{drawing}endstream", drawing.len()),
        ];
        let mut snapshot = "%PDF-1.4\n".to_string();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(snapshot.len());
            snapshot.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
        }
        let startxref = snapshot.len();
        snapshot.push_str("xref\n0 5\n0000000000 65535 f \n");
        for offset in offsets {
            snapshot.push_str(&format!("{offset:010} 00000 n \n"));
        }
        snapshot.push_str(&format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{startxref}\n%%EOF\n"));

        let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("pdfium-runtime/bin/pdfium.dll");
        let api = Pdfium::load(&runtime).unwrap();
        let pdf = api.open(snapshot.as_bytes()).unwrap();
        let paper = Paper { printable: [200, 400, 100, 100], sheet: [250, 500], offset: [20, 40] };
        let preview = paper.preview(&pdf, 1).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(preview)).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((info.width, info.height), (480, 960));
        let pixel = |x: usize, y: usize| &pixels[(y * info.line_size + x * 4)..][..4];
        assert_eq!(pixel(10, 10), [255, 255, 255, 255]);
        assert_eq!(pixel(230, 670), [255, 0, 0, 255]);
        assert_eq!(pixel(230, 350), [255, 255, 255, 255]);
    }
}
