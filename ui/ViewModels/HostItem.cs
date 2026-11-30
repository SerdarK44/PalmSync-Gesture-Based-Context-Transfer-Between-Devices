namespace PalmSync.Tray.ViewModels;

/// A host in the "Yakındaki / Kayıtlı bilgisayarlar" lists.
public class HostItem : ViewModelBase
{
    private string _ip = "";
    private ushort _port = 9001;
    private bool _isSaved;
    private bool _isOnline;

    public HostItem(string nodeId, string name) { NodeId = nodeId; Name = name; }

    public string NodeId { get; }
    public string Name { get; }

    public string Ip { get => _ip; set { if (Set(ref _ip, value)) OnPropertyChanged(nameof(Subtitle)); } }
    public ushort Port { get => _port; set => Set(ref _port, value); }

    public bool IsSaved
    {
        get => _isSaved;
        set { if (Set(ref _isSaved, value)) OnPropertyChanged(nameof(Subtitle)); }
    }

    public bool IsOnline
    {
        get => _isOnline;
        set { if (Set(ref _isOnline, value)) OnPropertyChanged(nameof(Subtitle)); }
    }

    public string Subtitle =>
        IsSaved && IsOnline ? "Açık — tek tıkla bağlan"
        : IsSaved ? $"Şu an görünmüyor (son adres {Ip}) — yine de dene"
        : "İlk kez: şifreyi bir kez gir";
}
