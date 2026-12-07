import { useEffect, useRef, useState, type ReactNode } from "react";
import { useI18n, type Language, type Translate } from "../i18n";
import { readDocumentInfo, type DocumentInfo } from "../services/pdf/documentInfo";
import { previewNativePage, type NativePrintSelection, type PreviewDecision } from "../services/pdf/nativePrint";
import { formatPrintRanges, pageAtPrintIndex, parsePrintRanges, printPageCount } from "../services/pdf/printRanges";
import type { ViewerController } from "../services/pdf/viewerController";

function Dialog(props: { title: string; onClose(): void; children: ReactNode; actions: ReactNode; className?: string }) {
  const ref = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const dialog = ref.current;
    if (dialog && !dialog.open) {
      dialog.showModal();
      // React's autoFocus runs before showModal. Focus again after opening so
      // a discard confirmation defaults to its safe primary (Cancel) action.
      dialog.querySelector<HTMLElement>("input:not([disabled]), button.primary-button:not([disabled])")?.focus();
    }
  }, []);
  return (
    <dialog
      ref={ref}
      className={props.className ? `dialog ${props.className}` : "dialog"}
      onCancel={(event) => {
        event.preventDefault();
        props.onClose();
      }}
    >
      <h2>{props.title}</h2>
      <div className="dialog-body">{props.children}</div>
      <div className="dialog-actions">{props.actions}</div>
    </dialog>
  );
}

export function PrintPreviewDialog(props: {
  selection: NativePrintSelection;
  pageCount: number;
  onDecision(decision: PreviewDecision): void;
}) {
  const { t } = useI18n();
  const { id, paperWidthMm, paperHeightMm } = props.selection;
  const [input, setInput] = useState(() => formatPrintRanges(props.selection.ranges));
  const [index, setIndex] = useState(0);
  const [preview, setPreview] = useState<{ page: number; url: string | null; loaded?: boolean }>();
  const ranges = parsePrintRanges(input, props.pageCount);
  const count = ranges ? printPageCount(ranges) : 0;
  const page = ranges ? pageAtPrintIndex(ranges, index) : undefined;
  const current = preview?.page === page ? preview : undefined;

  useEffect(() => {
    if (page === undefined) return;
    let disposed = false;
    let url: string | undefined;
    setPreview(undefined);
    void previewNativePage(id, page).then((buffer) => {
      if (disposed) return;
      url = URL.createObjectURL(new Blob([buffer], { type: "image/png" }));
      setPreview({ page, url });
    }).catch((error) => {
      if (disposed) return;
      console.error(error);
      setPreview({ page, url: null });
    });
    return () => {
      disposed = true;
      if (url) URL.revokeObjectURL(url);
    };
  }, [id, page]);

  const close = () => props.onDecision({ action: "cancel" });
  return (
    <Dialog
      title={t("printPreview")}
      className="print-preview-dialog"
      onClose={close}
      actions={
        <>
          <button type="button" className="text-button" onClick={close}>{t("cancel")}</button>
          <button type="button" className="primary-button" disabled={!ranges || !current?.loaded}
            onClick={() => ranges && props.onDecision({ action: "print", ranges })}>
            {t("print")}
          </button>
        </>
      }
    >
      <div className="print-preview-layout">
        <div className="print-preview-sheet" aria-live="polite">
          {current?.url ? (
            <img
              key={current.url}
              src={current.url}
              alt={t("printPreviewPage", { page: current.page, count: props.pageCount })}
              onLoad={() => setPreview((latest) => latest?.url === current.url ? { ...latest, loaded: true } : latest)}
              onError={() => setPreview((latest) => latest?.url === current.url ? { page: current.page, url: null } : latest)}
            />
          ) : (
            <p>{!ranges ? t("invalidPrintRange") : current ? t("printPreviewFailed") : t("printPreviewLoading")}</p>
          )}
        </div>
        <div className="print-preview-controls">
          <label htmlFor={`print-range-${id}`}>{t("printRanges")}</label>
          <input
            id={`print-range-${id}`}
            className="dialog-input"
            dir="ltr"
            maxLength={1024}
            aria-invalid={!ranges}
            value={input}
            placeholder="1-3, 5"
            onChange={(event) => { setInput(event.target.value); setIndex(0); }}
          />
          <p><strong>{t("printPaper")}</strong> <bdi>{formatPaperSize(paperWidthMm, paperHeightMm, t)}</bdi></p>
          <button type="button" className="text-button"
            onClick={() => props.onDecision({ action: "settings", ranges: ranges ?? props.selection.ranges })}>
            {t("printPaperSettings")}
          </button>
          {page !== undefined && (
            <div className="print-preview-navigation">
              <button type="button" className="text-button" disabled={index === 0}
                onClick={() => setIndex(index - 1)}>{t("previousPage")}</button>
              <button type="button" className="text-button" disabled={index + 1 >= count}
                onClick={() => setIndex(index + 1)}>{t("nextPage")}</button>
              <span>{t("printPreviewPage", { page, count: props.pageCount })}</span>
            </div>
          )}
        </div>
      </div>
    </Dialog>
  );
}

export function MessageDialog(props: { title: string; message: string; onClose(): void }) {
  const { t } = useI18n();
  return (
    <Dialog
      title={props.title}
      onClose={props.onClose}
      actions={
        <button type="button" className="primary-button" autoFocus onClick={props.onClose}>
          {t("ok")}
        </button>
      }
    >
      <p>{props.message}</p>
    </Dialog>
  );
}

export function ConfirmDialog(props: {
  title: string;
  message: string;
  confirmLabel: string;
  onConfirm(): void;
  onCancel(): void;
}) {
  const { t } = useI18n();
  return (
    <Dialog
      title={props.title}
      onClose={props.onCancel}
      actions={
        <>
          <button type="button" className="text-button" onClick={props.onConfirm}>
            {props.confirmLabel}
          </button>
          <button type="button" className="primary-button" autoFocus onClick={props.onCancel}>
            {t("cancel")}
          </button>
        </>
      }
    >
      <p>{props.message}</p>
    </Dialog>
  );
}

export function PasswordDialog(props: { wrong: boolean; onSubmit(password: string | null): void }) {
  const { t } = useI18n();
  const [password, setPassword] = useState("");
  return (
    <Dialog
      title={t("passwordTitle")}
      onClose={() => props.onSubmit(null)}
      actions={
        <>
          <button type="button" className="text-button" onClick={() => props.onSubmit(null)}>
            {t("cancel")}
          </button>
          <button type="submit" form="password-form" className="primary-button" disabled={!password}>
            {t("ok")}
          </button>
        </>
      }
    >
      <form
        id="password-form"
        onSubmit={(event) => {
          event.preventDefault();
          if (password) props.onSubmit(password);
        }}
      >
        <p>{props.wrong ? t("passwordWrong") : t("passwordPrompt")}</p>
        <input
          className="dialog-input"
          type="password"
          dir="ltr"
          autoFocus
          autoComplete="off"
          aria-label={t("password")}
          placeholder={t("password")}
          value={password}
          onChange={(event) => setPassword(event.target.value)}
        />
      </form>
    </Dialog>
  );
}

export function ProgressDialog(props: { message: string; onCancel(): void }) {
  const { t } = useI18n();
  return (
    <Dialog
      title={t("print")}
      onClose={props.onCancel}
      actions={
        <button type="button" className="text-button" onClick={props.onCancel}>
          {t("cancel")}
        </button>
      }
    >
      <p aria-live="polite">{props.message}</p>
    </Dialog>
  );
}

function formatBytes(bytes: number, language: Language) {
  const format = (value: number, unit: string) =>
    `${value.toLocaleString(language, { maximumFractionDigits: value < 10 ? 2 : 1 })} ${unit}`;
  if (bytes < 1024) return format(bytes, "B");
  if (bytes < 1024 ** 2) return format(bytes / 1024, "KB");
  if (bytes < 1024 ** 3) return format(bytes / 1024 ** 2, "MB");
  return format(bytes / 1024 ** 3, "GB");
}

const PAPER_SIZES: [string, number, number][] = [
  ["A3", 297, 420],
  ["A4", 210, 297],
  ["A5", 148, 210],
  ["Letter", 215.9, 279.4],
  ["Legal", 215.9, 355.6],
];

function formatPageSize(size: { width: number; height: number }, t: Translate) {
  const mm = (points: number) => (points / 72) * 25.4;
  return formatPaperSize(mm(size.width), mm(size.height), t);
}

function formatPaperSize(width: number, height: number, t: Translate) {
  const short = Math.min(width, height);
  const long = Math.max(width, height);
  const paper = PAPER_SIZES.find(([, w, h]) => Math.abs(w - short) < 2 && Math.abs(h - long) < 2);
  const orientation = t(height >= width ? "portrait" : "landscape");
  const dimensions = `${width.toFixed(0)} × ${height.toFixed(0)} mm`;
  return `${dimensions} (${paper ? `${paper[0]}, ` : ""}${orientation})`;
}

export function PropertiesDialog(props: {
  controller: ViewerController;
  fileName: string;
  filePath?: string;
  onClose(): void;
}) {
  const { t, language } = useI18n();
  const [info, setInfo] = useState<DocumentInfo | null>(null);

  useEffect(() => {
    const doc = props.controller.document;
    if (!doc) return;
    let stale = false;
    void readDocumentInfo(doc).then((value) => !stale && setInfo(value));
    return () => {
      stale = true;
    };
  }, [props.controller]);

  const date = (value?: Date) =>
    value?.toLocaleString(language, { dateStyle: "medium", timeStyle: "short" });
  const folder = props.filePath?.replace(/[\\/][^\\/]*$/, "");
  const rows: [string, string | undefined][] = [
    [t("propFileName"), props.fileName],
    [t("propFileSize"), info?.fileSize !== undefined ? formatBytes(info.fileSize, language) : undefined],
    [t("propLocation"), folder],
    [t("propTitle"), info?.title],
    [t("propAuthor"), info?.author],
    [t("propSubject"), info?.subject],
    [t("propKeywords"), info?.keywords],
    [t("propCreated"), date(info?.created)],
    [t("propModified"), date(info?.modified)],
    [t("propCreator"), info?.creator],
    [t("propProducer"), info?.producer],
    [t("propVersion"), info?.pdfVersion],
    [t("propPageCount"), info ? String(info.pageCount) : undefined],
    [t("propPageSize"), info?.pageSize ? formatPageSize(info.pageSize, t) : undefined],
  ];

  return (
    <Dialog
      title={t("documentProperties")}
      onClose={props.onClose}
      actions={
        <button type="button" className="primary-button" autoFocus onClick={props.onClose}>
          {t("close")}
        </button>
      }
    >
      <dl className="properties">
        {rows.map(([label, value]) => (
          <div key={label}>
            <dt>{label}</dt>
            <dd dir="auto">{value || "–"}</dd>
          </div>
        ))}
      </dl>
    </Dialog>
  );
}
