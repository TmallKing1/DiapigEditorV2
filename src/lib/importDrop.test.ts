import { beforeEach, expect, it, vi } from "vitest";
import { stringifyDialog } from "../model/codec";
import { newDoc } from "../model/types";
import { newTaskDoc } from "../model/task";
import { stringifyTaskChain } from "../model/taskCodec";
import { dlg } from "./dialog.svelte";
import { tsk } from "./task.svelte";
import { importDrop } from "./fileSession.svelte";
import { readTextAt, saveJson, writeText } from "./files";
import { nav } from "./nav.svelte";
import { closeAsk, runAsk, ui } from "./ui.svelte";

vi.mock("./settings.svelte", () => ({ settings: { autoSave: false } }));
vi.mock("./files", async original => ({
  ...(await original<typeof import("./files")>()),
  readTextAt: vi.fn(), saveJson: vi.fn(), writeText: vi.fn(),
}));

const path = "C:/剧情.JSON";
const dialog = () => newDoc({ dialog: "1", node: "2", branch: "3", beginEnd: "4" });
const task = () => newTaskDoc({ chain: "5", task: "6" }, "任务");
const drop = () => importDrop([path], () => true);

beforeEach(() => {
  vi.resetAllMocks();
  closeAsk();
  nav.homeTab = "dialog";
  dlg.load({ doc: dialog(), clipboard: null }, "旧.json", "C:/旧.json");
  tsk.load({ doc: task(), clipboard: null }, "任务.json", "C:/任务.json");
  vi.mocked(readTextAt).mockResolvedValue({ path, name: "剧情.JSON", text: stringifyDialog(dialog()) });
});

it("按内容切换到任务链，保留本地路径和原对话", async () => {
  const old = dlg.doc;
  vi.mocked(readTextAt).mockResolvedValue({ name: "剧情.JSON", text: "\uFEFF" + stringifyTaskChain(task()) });
  await drop();
  expect(nav.homeTab).toBe("task");
  expect(tsk.filePath).toBe(path);
  expect(dlg.doc).toBe(old);
  expect(ui.ask).toBeNull();
});

it("拦截多文件、非 JSON、不可用页面和结构损坏的文件", async () => {
  dlg.commit({ doc: dialog(), clipboard: null });
  const old = dlg.doc;
  await importDrop([path, path], () => true);
  await importDrop(["a.txt"], () => true);
  await importDrop([path], () => false);
  expect(readTextAt).not.toHaveBeenCalled();
  vi.mocked(readTextAt).mockResolvedValue({ name: "坏.json", text: '{"type":"Struct","value":[{"param_type":"StructList"}]}' });
  await drop();
  expect(ui.ask).toBeNull();
  expect(dlg.doc).toBe(old);
});

it("取消确认或取消新文档另存为都保留原文档，放弃才替换", async () => {
  dlg.load({ doc: dialog(), clipboard: null }, "");
  const old = dlg.doc;
  await drop();
  runAsk(ui.ask!.actions[2]);
  expect(dlg.doc).toBe(old);
  await drop();
  vi.mocked(saveJson).mockResolvedValue(null);
  runAsk(ui.ask!.actions[0]);
  await vi.waitFor(() => expect(dlg.busy).toBe(false));
  expect(saveJson).toHaveBeenCalledOnce();
  expect(dlg.doc).toBe(old);
  await drop();
  runAsk(ui.ask!.actions[1]);
  expect(dlg.filePath).toBe(path);
});

it("写入失败后保留修改，重试成功后才导入", async () => {
  dlg.commit({ doc: dialog(), clipboard: null });
  vi.mocked(writeText).mockRejectedValueOnce(new Error("只读")).mockResolvedValueOnce({
    path: dlg.filePath, name: dlg.fileName, text: "",
  });
  await drop();
  runAsk(ui.ask!.actions[0]);
  await vi.waitFor(() => expect(dlg.busy).toBe(false));
  expect(dlg.dirty).toBe(true);
  await drop();
  runAsk(ui.ask!.actions[0]);
  await vi.waitFor(() => expect(dlg.filePath).toBe(path));
  expect(dlg.dirty).toBe(false);
});

it("跨页签时可以同时保存两份，避免覆盖后台任务链", async () => {
  dlg.commit({ doc: dialog(), clipboard: null });
  tsk.commit({ doc: task(), clipboard: null });
  vi.mocked(readTextAt).mockResolvedValue({ name: "剧情.JSON", text: stringifyTaskChain(task()) });
  vi.mocked(writeText).mockImplementation(async (path, text) => ({ name: path, path, text }));
  await drop();
  runAsk(ui.ask!.actions[0]);
  await vi.waitFor(() => expect(tsk.filePath).toBe(path));
  expect(writeText).toHaveBeenCalledTimes(2);
  expect(dlg.dirty).toBe(false);
});

it("拖回当前路径再选择保存，不载入保存前的旧内容", async () => {
  dlg.commit({ doc: dialog(), clipboard: null });
  const old = dlg.doc;
  vi.mocked(writeText).mockResolvedValue({ path: dlg.filePath, name: dlg.fileName, text: "" });
  await importDrop(["c:\\旧.JSON"], () => true);
  runAsk(ui.ask!.actions[0]);
  await vi.waitFor(() => expect(dlg.busy).toBe(false));
  expect(dlg.doc).toBe(old);
  expect(dlg.dirty).toBe(false);
});
