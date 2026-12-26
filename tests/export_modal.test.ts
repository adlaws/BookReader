import { beforeEach, describe, expect, it, vi } from "vitest";
import { countChapterFiles, renderExportModal, sanitizeExportFilename } from "../src/components/export_modal";
import { state } from "../src/state";

describe("export_modal", () => {
  beforeEach(() => {
    document.body.innerHTML = "";
    delete window.__BOOKREADER_MOCK__;
    state.bootstrap = null;
    state.activeModal = "export";
    state.exportProgress = null;
    state.toc = [];
    state.sentences = [
      {
        id: 0,
        text: "First sentence.",
        page: 1,
        paragraph_idx: 0,
        is_paragraph_end: true,
        is_section_break: false,
        chapter_idx: 0,
      },
    ];
    state.activeBook = {
      id: "book-1",
      title: "Dune: Messiah?",
      format: "epub",
      stored_filename: "book-1.epub",
      original_filename: "dune.epub",
      added_at: 1,
      last_opened_at: 2,
      current_sentence_idx: 0,
      current_page: 1,
      scroll_y: 0,
      total_sentences: 1,
      total_words: 2,
      pdf_header_ignore_pct: 0.06,
      pdf_footer_ignore_pct: 0.06,
      bookmarks: [],
      cover_filename: "book-1.png",
    };
  });

  it("sanitizes book titles into safe cross-platform export filenames", () => {
    expect(sanitizeExportFilename('My: Book / Vol. 1? * <Test>|"One"')).toBe(
      "My_ Book _ Vol. 1_ _ _Test___One_",
    );
    expect(sanitizeExportFilename("...   ...")).toBe("audiobook");
    expect(sanitizeExportFilename("CON")).toBe("CON_book");
    expect(sanitizeExportFilename("  nul  ")).toBe("nul_book");
    expect(sanitizeExportFilename("A\u0000B\nC\tD")).toBe("AB C D");
    expect(sanitizeExportFilename("x".repeat(200)).length).toBeLessThanOrEqual(120);
  });

  it("passes sanitized defaultPath and forwards Android content:// or desktop paths to start_audio_export", async () => {
    const invokeMock = vi.fn().mockResolvedValue("job-1");
    const saveDialogMock = vi
      .fn()
      .mockResolvedValueOnce("content://com.android.providers.downloads.documents/document/42")
      .mockResolvedValueOnce("C:\\Users\\Alice\\Music\\Dune_ Messiah_.mp3")
      .mockResolvedValueOnce(null);

    window.__BOOKREADER_MOCK__ = {
      invoke: invokeMock,
      listen: vi.fn().mockResolvedValue(() => {}),
      openDialog: vi.fn().mockResolvedValue(null),
      saveDialog: saveDialogMock,
    };

    const host = document.createElement("div");
    document.body.appendChild(host);
    const toastMock = vi.fn();

    renderExportModal(host, { onClose: vi.fn(), onToast: toastMock });

    // 1. Android content:// URI returned by saveDialog
    host.querySelector<HTMLButtonElement>("#btn-start-export")!.click();
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));

    expect(saveDialogMock).toHaveBeenNthCalledWith(1, {
      defaultPath: "Dune_ Messiah_.mp3",
      filters: [{ name: "MP3", extensions: ["mp3"] }],
    });
    expect(invokeMock).toHaveBeenNthCalledWith(1, "start_audio_export", {
      req: expect.objectContaining({
        book_id: "book-1",
        output_path: "content://com.android.providers.downloads.documents/document/42",
      }),
    });

    // 2. Desktop filesystem path returned by saveDialog
    host.querySelector<HTMLButtonElement>("#btn-start-export")!.click();
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(2));
    expect(invokeMock).toHaveBeenNthCalledWith(2, "start_audio_export", {
      req: expect.objectContaining({
        output_path: "C:\\Users\\Alice\\Music\\Dune_ Messiah_.mp3",
      }),
    });

    // 3. Cancelled saveDialog does not start export
    host.querySelector<HTMLButtonElement>("#btn-start-export")!.click();
    await vi.waitFor(() => expect(saveDialogMock).toHaveBeenCalledTimes(3));
    expect(invokeMock).toHaveBeenCalledTimes(2);
    expect(toastMock).not.toHaveBeenCalled();
  });

  it("offers a per-chapter scope only when the book has a TOC and sends chapters with the export", async () => {
    const host = document.createElement("div");
    document.body.appendChild(host);
    renderExportModal(host, { onClose: vi.fn(), onToast: vi.fn() });
    expect(host.querySelector('#exp-scope option[value="chapters"]')).toBeNull();

    state.sentences = Array.from({ length: 30 }, (_, id) => ({ ...state.sentences[0], id }));
    state.toc = [
      { title: "One", sentence_idx: 5, page: null, level: 1 },
      { title: "One, part A", sentence_idx: 5, page: null, level: 2 },
      { title: "Two", sentence_idx: 20, page: null, level: 1 },
      { title: "Stale", sentence_idx: 99, page: null, level: 1 },
    ];
    const invokeMock = vi.fn().mockResolvedValue("job-1");
    window.__BOOKREADER_MOCK__ = {
      invoke: invokeMock,
      listen: vi.fn().mockResolvedValue(() => {}),
      openDialog: vi.fn().mockResolvedValue(null),
      saveDialog: vi.fn().mockResolvedValue("/music/Dune.mp3"),
    };
    renderExportModal(host, { onClose: vi.fn(), onToast: vi.fn() });
    const scope = host.querySelector<HTMLSelectElement>("#exp-scope")!;
    // Front matter (sentences 0-4) plus two distinct chapter starts.
    expect(scope.querySelector('option[value="chapters"]')!.textContent).toContain("(3)");

    scope.value = "chapters";
    scope.dispatchEvent(new Event("change"));
    host.querySelector<HTMLButtonElement>("#btn-start-export")!.click();
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    expect(invokeMock).toHaveBeenCalledWith("start_audio_export", {
      req: expect.objectContaining({
        scope: "chapters",
        chapters: [
          { title: "One", sentence_idx: 5, level: 1 },
          { title: "One, part A", sentence_idx: 5, level: 2 },
          { title: "Two", sentence_idx: 20, level: 1 },
        ],
      }),
    });
    expect(countChapterFiles([{ title: "A", sentence_idx: 0, level: 1 }])).toBe(1);
  });
});
