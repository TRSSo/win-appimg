using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class NotepadProbe
{
    private delegate bool ChildProc(IntPtr window, IntPtr data);
    [DllImport("user32.dll")]
    private static extern bool EnumWindows(ChildProc callback, IntPtr data);
    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetWindowText(IntPtr window, StringBuilder text, int size);
    [DllImport("user32.dll")]
    private static extern bool EnumChildWindows(IntPtr window, ChildProc callback, IntPtr data);
    [DllImport("user32.dll")]
    private static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetClassName(IntPtr window, StringBuilder name, int size);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr SendMessageTimeout(IntPtr window, uint message, IntPtr wparam,
        IntPtr lparam, uint flags, uint timeout, out IntPtr result);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool PostMessage(IntPtr window, uint message, IntPtr wparam, IntPtr lparam);

    public static bool TryChooseDialog(uint pid, string englishTitle, string chineseTitle, int command)
    {
        IntPtr dialog = IntPtr.Zero;
        EnumWindows((window, data) =>
        {
            GetWindowThreadProcessId(window, out uint owner);
            if (owner != pid || !IsWindowVisible(window))
                return true;
            var title = new StringBuilder(256);
            GetWindowText(window, title, title.Capacity);
            string text = title.ToString();
            if (!text.StartsWith(englishTitle + " - win-appimg v", StringComparison.Ordinal) &&
                !text.StartsWith(chineseTitle + " - win-appimg v", StringComparison.Ordinal))
                return true;
            dialog = window;
            return false;
        }, IntPtr.Zero);
        if (dialog == IntPtr.Zero)
            return false;
        const uint clickButton = 0x400 + 102; // TDM_CLICK_BUTTON
        if (!PostMessage(dialog, clickButton, new IntPtr(command), IntPtr.Zero))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "Could not choose the test dialog button.");
        return true;
    }

    [DllImport("user32.dll", EntryPoint = "SendMessageTimeoutW", CharSet = CharSet.Unicode)]
    private static extern IntPtr ReadWindowText(IntPtr window, uint message, IntPtr wparam,
        StringBuilder buffer, uint flags, uint timeout, out IntPtr result);

    public static string WindowDetails(uint pid)
    {
        var captions = new System.Collections.Generic.List<string>();
        EnumWindows((window, data) =>
        {
            GetWindowThreadProcessId(window, out uint owner);
            if (owner != pid || !IsWindowVisible(window))
                return true;
            var title = new StringBuilder(256);
            if (GetWindowText(window, title, title.Capacity) != 0)
                captions.Add(title.ToString());
            EnumChildWindows(window, (child, unused) =>
            {
                var type = new StringBuilder(32);
                GetClassName(child, type, type.Capacity);
                if (type.ToString() == "Static")
                {
                    var buffer = new StringBuilder(512);
                    if (ReadWindowText(child, 0x000d, (IntPtr)buffer.Capacity, buffer, 2, 150, out IntPtr length) != IntPtr.Zero &&
                        length != IntPtr.Zero)
                        captions.Add(buffer.ToString());
                }
                return true;
            }, IntPtr.Zero);
            return true;
        }, IntPtr.Zero);
        return string.Join(" / ", captions);
    }

    public static string WindowTitles(uint pid)
    {
        var titles = new System.Collections.Generic.List<string>();
        EnumWindows((window, data) =>
        {
            GetWindowThreadProcessId(window, out uint owner);
            if (owner == pid && IsWindowVisible(window))
            {
                var title = new StringBuilder(256);
                if (GetWindowText(window, title, title.Capacity) != 0)
                    titles.Add(title.ToString());
            }
            return true;
        }, IntPtr.Zero);
        return string.Join(", ", titles);
    }

    public static void PostCommand(IntPtr window, int command)
    {
        if (!PostMessage(window, 0x111, new IntPtr(command), IntPtr.Zero))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "Could not queue Notepad++ menu command " + command);
    }

    private static bool TrySend(IntPtr window, uint message, int arg, uint timeout, out IntPtr result) =>
        SendMessageTimeout(window, message, new IntPtr(arg), IntPtr.Zero, 2, timeout, out result) != IntPtr.Zero;

    public static long Send(IntPtr window, uint message, int arg)
    {
        if (!TrySend(window, message, arg, 5000, out IntPtr result))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "Notepad++ did not complete message " + message);
        return result.ToInt64();
    }

    public static uint WindowPid(IntPtr window)
    {
        GetWindowThreadProcessId(window, out uint pid);
        return pid;
    }

    public static IntPtr FindReadyWindow(string document, string expected)
    {
        IntPtr found = IntPtr.Zero;
        EnumWindows((window, data) =>
        {
            var title = new StringBuilder(256);
            if (!IsWindowVisible(window) || GetWindowText(window, title, title.Capacity) == 0 ||
                title.ToString().IndexOf(document, StringComparison.OrdinalIgnoreCase) < 0)
                return true;
            IntPtr editor = FindEditor(window, expected.Length);
            if (editor == IntPtr.Zero || ReadAscii(editor) != expected)
                return true;
            found = window;
            return false;
        }, IntPtr.Zero);
        return found;
    }

    public static IntPtr FindEditor(IntPtr parent, int length)
    {
        IntPtr found = IntPtr.Zero;
        EnumChildWindows(parent, (window, data) =>
        {
            var name = new StringBuilder(32);
            if (IsWindowVisible(window) && GetClassName(window, name, name.Capacity) != 0 &&
                name.ToString() == "Scintilla" && TrySend(window, 2006, 0, 200, out IntPtr size) &&
                size.ToInt64() == length)
            {
                found = window;
                return false;
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    public static string ReadAscii(IntPtr editor)
    {
        long length = Send(editor, 2006, 0); // SCI_GETLENGTH
        if (length < 0 || length > 32)
            throw new InvalidOperationException("Unexpected test document length: " + length);
        var result = new StringBuilder((int)length);
        for (int i = 0; i < length; ++i)
            result.Append((char)(Send(editor, 2007, i) & 255)); // SCI_GETCHARAT
        return result.ToString();
    }
}
