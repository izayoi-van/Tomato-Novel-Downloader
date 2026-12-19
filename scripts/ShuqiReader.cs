// Microsoft Edge WebView2. This helper has no general purpose URL or script interface.
using System;
using System.IO;
using System.Text;
using System.Windows.Forms;
using System.Threading.Tasks;
using Microsoft.Web.WebView2.Core;
using Microsoft.Web.WebView2.WinForms;
using System.Web.Script.Serialization;

internal sealed class ShuqiReader : Form
{
    private readonly WebView2 browser = new WebView2 { Dock = DockStyle.Fill };
    private readonly Uri chapter;
    private readonly Timer deadline = new Timer { Interval = 35000 };
    protected override bool ShowWithoutActivation { get { return true; } }

    [STAThread]
    private static int Main(string[] args)
    {
        ulong bid, cid;
        if (args.Length != 2 || !ulong.TryParse(args[0], out bid) || !ulong.TryParse(args[1], out cid)
            || bid == 0 || cid == 0) return 2;
        Application.EnableVisualStyles();
        Environment.ExitCode = 3;
        using (var form = new ShuqiReader(bid, cid)) Application.Run(form);
        return Environment.ExitCode;
    }

    public ShuqiReader(ulong book, ulong part)
    {
        chapter = new Uri("https://shuqi.com/reader?bid=" + book + "&cid=" + part);
        Text = "书旗中文网 · 公开章节";
        Width = 920;
        Height = 800;
        ShowInTaskbar = false;
        Opacity = 0;
        Controls.Add(browser);
        deadline.Tick += (s, e) => Finish(4, "");
        Shown += LoadReader;
    }

    private void Finish(int code, string html)
    {
        if (IsDisposed || Disposing) return;
        deadline.Stop();
        Environment.ExitCode = code;
        if (code == 0)
        {
            File.WriteAllText("chapter.html", html, new UTF8Encoding(false));
        }
        Close();
    }

    private async void LoadReader(object sender, EventArgs args)
    {
        try
        {
            deadline.Start();
            var env = await CoreWebView2Environment.CreateAsync(null, Path.Combine(Environment.CurrentDirectory, "profile"));
            await browser.EnsureCoreWebView2Async(env);
            var web = browser.CoreWebView2;
            web.Settings.AreHostObjectsAllowed = false;
            web.Settings.IsWebMessageEnabled = false;
            web.Settings.IsPasswordAutosaveEnabled = false;
            web.Settings.IsGeneralAutofillEnabled = false;
            web.NewWindowRequested += (s, e) => e.Handled = true;
            web.DownloadStarting += (s, e) => e.Cancel = true;
            web.PermissionRequested += (s, e) => e.State = CoreWebView2PermissionState.Deny;
            web.NavigationStarting += (s, e) => { if (e.Uri != chapter.AbsoluteUri) e.Cancel = true; };
            web.WebResourceResponseReceived += (s, e) =>
            {
                if (e.Request.Uri != chapter.AbsoluteUri || e.Response.StatusCode != 429) return;
                try
                {
                    var headers = e.Response.Headers;
                    if (!headers.Contains("Retry-After")) return;
                    var value = headers.GetHeader("Retry-After");
                    ulong seconds;
                    if (!UInt64.TryParse(value, out seconds))
                    {
                        DateTimeOffset next;
                        if (!DateTimeOffset.TryParse(value, System.Globalization.CultureInfo.InvariantCulture,
                            System.Globalization.DateTimeStyles.AssumeUniversal, out next)) return;
                        seconds = (ulong)Math.Max(0, Math.Ceiling((next - DateTimeOffset.UtcNow).TotalSeconds));
                    }
                    File.WriteAllText("retry-after.txt", seconds.ToString(System.Globalization.CultureInfo.InvariantCulture));
                }
                catch (Exception) { /* The downloader uses its conservative default delay. */ }
            };
            web.NavigationCompleted += OnPage;
            web.Navigate(chapter.AbsoluteUri);
        }
        catch { Finish(5, ""); }
    }

    private async void OnPage(object sender, CoreWebView2NavigationCompletedEventArgs args)
    {
        try
        {
            if (!args.IsSuccess || args.HttpStatusCode != 200)
            {
                BeginInvoke(new Action(() => Finish(args.HttpStatusCode == 429 ? 9 : 6, "")));
                return;
            }
            var json = new JavaScriptSerializer();
            string title = Environment.GetEnvironmentVariable("TOMATO_SHUQI_TITLE");
            if (String.IsNullOrWhiteSpace(title)) { Finish(2,""); return; }
            // The reader also places the preceding chapter above the requested one.
            // Compare the headings in C# so no imported string ever becomes script.
            var expected = System.Text.RegularExpressions.Regex.Replace(title, @"\s+", "");
            for (int i=0; i<75 && !IsDisposed; ++i)
            {
                await Task.Delay(320);
                if (IsDisposed) return;
                if (browser.CoreWebView2.Source != chapter.AbsoluteUri) { Finish(6,""); return; }
                string raw = await browser.ExecuteScriptAsync(
                    @"(function(){
                        const rows=[];
                        for(const el of document.querySelectorAll('.js-chapContainer:not(.loading) .chapter-content')){
                        if(el.offsetHeight===0) continue;
                        const h=el.querySelector('h3.chapter-title');
                        if(!h || !h.innerText || el.innerText.length<80) continue;
                        const box=document.createElement('div');
                        box.className='chapter-content';
                        const heading=document.createElement('h3');
                        heading.className='chapter-title';
                        heading.textContent=h.innerText.trim();
                        box.appendChild(heading);
                        const visible=el.innerText.trim();
                        if(!visible.startsWith(heading.textContent)) continue;
                        for(const line of visible.slice(heading.textContent.length).split(/\n+/)){
                          if(!line.trim()) continue;
                          const p=document.createElement('p'); p.textContent=line.trim(); box.appendChild(p);
                        }
                        rows.push([heading.textContent.replace(/\s+/g,''),'<div class=""js-chapContainer"">'+box.outerHTML+'</div>']);
                        }
                        return rows;
                    })()");
                var rows=json.Deserialize<string[][]>(raw);
                if (rows == null) continue;
                foreach (var row in rows)
                    if (row.Length == 2 && row[0] == expected) { Finish(0, row[1]); return; }
            }
            Finish(7,"");
        }
        catch { Finish(8,""); }
    }
}
