import { ProviderChooser } from "@/components/setup/ProviderChooser";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { cloudFolderExamples } from "@/lib/os";

type ChangeCloudFolderDialogProps = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
};

export function ChangeCloudFolderDialog({
  open,
  onOpenChange,
}: ChangeCloudFolderDialogProps) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Choose a cloud folder</DialogTitle>
          <DialogDescription>
            {`Dotlore syncs through a folder you already sync — ${cloudFolderExamples()}, or any other.`}
          </DialogDescription>
        </DialogHeader>
        <ProviderChooser
          onApplied={() => onOpenChange(false)}
          onCancel={() => onOpenChange(false)}
        />
      </DialogContent>
    </Dialog>
  );
}
